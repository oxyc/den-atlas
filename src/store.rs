//! The store on disk: the one impure step, and the shapes the serving path reads out of it.
//!
//! The format and its decoder are not here. `den-spec wire/store-v5.md` is the current contract and
//! `den_store` is the reader, in den-core, because that crate must also compile for the browser and for
//! tvOS where `memmap2` does not. What belongs here is the part that touches the filesystem: map the
//! file, verify it once, and keep the mapping alive for the life of the process.
//!
//! # Why mmap and not `read`
//!
//! Loading the dataset used to be ~210 MB of JSON parsed into owned Rust structures: 800 ms before the
//! first query could be answered, and a peak of 552 MB against a 1 GB container limit — of which ~290 MB
//! was a `serde_json` arena that never went back to the OS. A mapped store is addressed in place: no
//! parse, no copy, and the pages are clean and reclaimable rather than anonymous and pinned.
//!
//! One caveat, because it decides where the dataset should live: mapping a file on **tmpfs** buys none of
//! that. tmpfs pages *are* RAM and are charged to the cgroup, so the store would simply be resident.
//! `/var/lib/den/atlas-data` is tmpfs in the author's deployment; moving it to disk is what makes this pay.

use den_store::{Store, StoreError, StoreTable};
use memmap2::Mmap;
use serde::Serialize;
use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A mapped store, and the table proving it was verified.
///
/// Opened ONCE per process, by `Dataset::load`, and shared (`Arc`) with everything that reads it: the
/// catalog's posters, TMDB's joins and every index load. Each of those used to open the file itself, and
/// each open hashed all of it again — three times at boot, again on every index reload after an idle
/// release, and twice a day for TMDB.
///
/// Holding the mapping also pins the GENERATION: `atlas-dataset-sync` renames a new store over the old one
/// and then restarts this process, so a reload in between reads the store this process verified, never a
/// newer file beside a manifest that does not describe it.
///
/// `Debug` names the store, never its contents — 131 MB in a test failure helps nobody.
pub struct MappedStore {
    path: PathBuf,
    map: Mmap,
    table: StoreTable,
    /// The validated public maturity column, indexed by store row. `minimum_ages()` validates every byte,
    /// so retaining this owned view makes candidate eligibility O(1) instead of rescanning the column.
    minimum_ages: Box<[Option<u8>]>,
    /// Audience-intent decisions at the contract's 0.5 floor: (made for children, made for teens).
    /// Missing or malformed evidence stays false, so Kid discovery fails closed without degrading Owner use.
    kid_audience: Box<[(bool, bool)]>,
    /// Whether a Kid may never see the title unless an owner approves it: it depicts one of `KID_VETO_WARNINGS`
    /// and is not made for children (den-spec profiles-v1 §5). Made for teens does not lift it: that is American
    /// Pie and Superbad as much as Divergent.
    kid_veto: Box<[bool]>,
    /// Validated official observations, owned once at load so a detail request never rescans all observations.
    maturity_ratings: Box<[Vec<PublicMaturityRating>]>,
    /// The `keys` column, copied once (~0.5 MB): the one (type, TMDB id) → row lookup. Through a view, every
    /// lookup first found the section by name — a linear scan of the section table, decoding each name —
    /// and that, not the binary search, was most of what a per-title lookup cost.
    keys: Box<[u64]>,
    /// The store's `votes` column, when it carries one, held for the same reason.
    votes: Option<Box<[u32]>>,
    #[cfg(test)]
    minimum_age_view_builds: AtomicUsize,
    #[cfg(test)]
    minimum_age_lookups: AtomicUsize,
}

/// One redistributable official classification observation returned by `/index/title`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicMaturityRating {
    pub authority: String,
    pub authority_id: String,
    pub rating: String,
    pub normalized_age: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assessed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_minutes: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

impl std::fmt::Debug for MappedStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedStore")
            .field("path", &self.path)
            .field("dataset_version", &self.table.dataset_version())
            .field("rows", &self.table.rows())
            .field("bytes", &self.map.len())
            .finish()
    }
}

impl MappedStore {
    /// Map and verify. The content hash is checked over the whole file here, once — about 1 ms per MB,
    /// paid at load so that no query pays it.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        // SAFETY: the store is a file we published and the box treats as read-only. A concurrent writer
        // truncating it would be undefined behaviour, which is why `atlas-dataset-sync` stages a new
        // generation beside the old one and renames, rather than writing in place.
        let map = || unsafe { Mmap::map(&file) }.map_err(|e| format!("{}: {e}", path.display()));
        // Verified through a mapping of its own, which is then dropped. The hash reads every page of the
        // file, so every page ends up resident in the mapping it read through: ~143 MB charged to the
        // process for as long as that mapping lives — which, for the one this returns, is the life of the
        // process. The mapping kept is made afresh from the same open file, so it is the same bytes and
        // holds only the pages later reads touch.
        let (table, verified) = {
            let verifying = map()?;
            let table = StoreTable::open(&verifying).map_err(|e| format!("{}: {e}", path.display()))?;
            (table, verifying.len())
        };
        let map = map()?;
        if map.len() != verified {
            return Err(format!("{}: changed size while it was being opened", path.display()));
        }
        let (minimum_ages, kid_audience, kid_veto, maturity_ratings, keys, votes) = {
            let view = table.view(&map);
            // Absent, every lookup answers "not held", as `Store::row_of` did.
            let keys: Box<[u64]> = view.per_row::<u64>("keys").unwrap_or(&[]).into();
            let votes = view.per_row::<u32>("votes").ok().map(Box::from);
            let ages = view.minimum_ages().map_err(|e| format!("{}: {e}", path.display()))?;
            let minimum_ages = (0..table.rows()).map(|row| ages.get(den_store::Row(row))).collect();
            let kid_audience = kid_audience_rows(&view, table.rows());
            let kid_veto = kid_veto_rows(&view, &kid_audience);
            let ratings = view.maturity_ratings().map_err(|e| format!("{}: {e}", path.display()))?;
            let maturity_ratings = (0..table.rows())
                .map(|row| {
                    ratings
                        .get(den_store::Row(row))
                        .map(|rating| PublicMaturityRating {
                            authority: rating.authority.to_owned(),
                            authority_id: rating.authority_id.to_owned(),
                            rating: rating.rating.to_owned(),
                            normalized_age: rating.normalized_age,
                            assessed: rating.assessed.map(str::to_owned),
                            runtime_minutes: rating.runtime_minutes,
                            format: rating.format.map(str::to_owned),
                        })
                        .collect()
                })
                .collect();
            (minimum_ages, kid_audience, kid_veto, maturity_ratings, keys, votes)
        };
        Ok(Self {
            path: path.to_owned(),
            map,
            table,
            minimum_ages,
            kid_audience,
            kid_veto,
            maturity_ratings,
            keys,
            votes,
            #[cfg(test)]
            minimum_age_view_builds: AtomicUsize::new(1),
            #[cfg(test)]
            minimum_age_lookups: AtomicUsize::new(0),
        })
    }

    /// The file this was opened from, for messages.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A view for reading. Free — the hash was checked when this was opened.
    pub fn view(&self) -> Store<'_> {
        self.table.view(&self.map)
    }

    pub fn rows(&self) -> usize {
        self.table.rows()
    }

    /// The `datasetVersion` stamped into the store, for checking it against the manifest that named it.
    pub fn dataset_version(&self) -> &str {
        self.table.dataset_version()
    }

    pub fn bytes(&self) -> usize {
        self.map.len()
    }

    /// A title's store row: the one place a (type, TMDB id) becomes the row every column is read by.
    pub fn row_of(&self, media_type: den_index::MediaType, tmdb_id: u32) -> Option<usize> {
        let want = (u64::from(media_type == den_index::MediaType::Tv) << 32) | u64::from(tmdb_id);
        self.keys.binary_search(&want).ok()
    }

    /// A title's IMDb id (`tt…`), where the store holds one for it.
    pub fn imdb_id(&self, media_type: den_index::MediaType, tmdb_id: u32) -> Option<&str> {
        let row = self.row_of(media_type, tmdb_id)?;
        let view = self.view();
        let id = *view.per_row::<u32>("imdb").ok()?.get(row)?;
        view.strings().ok()?.get(id).filter(|imdb| imdb.starts_with("tt"))
    }

    /// The store's own vote count for a row; `None` when the store carries no `votes` column.
    pub fn votes(&self, row: usize) -> Option<u32> {
        self.votes.as_ref()?.get(row).copied()
    }

    /// The public-authority minimum age for one TMDB title, or unknown when the title or rating is absent.
    pub fn minimum_age(&self, media_type: den_index::MediaType, tmdb_id: u32) -> Option<u8> {
        #[cfg(test)]
        self.minimum_age_lookups.fetch_add(1, Ordering::Relaxed);
        let row = self.row_of(media_type, tmdb_id)?;
        self.minimum_ages.get(row).copied().flatten()
    }

    /// Whether the store has affirmative audience-intent evidence for this Kid catalogue band, and the title is
    /// not one a Kid is vetoed from (`kid_vetoed`).
    pub fn kid_audience_relevant(
        &self,
        media_type: den_index::MediaType,
        tmdb_id: u32,
        band: crate::maturity::KidAudience,
    ) -> bool {
        let Some(row) = self.row_of(media_type, tmdb_id) else { return false };
        let (child, teen) = self.kid_audience.get(row).copied().unwrap_or_default();
        !self.kid_veto.get(row).copied().unwrap_or(false)
            && (child || (band == crate::maturity::KidAudience::ChildOrTeen && teen))
    }

    /// Whether a Kid may not open this title whatever its age (`kid_veto`).
    pub fn kid_vetoed(&self, media_type: den_index::MediaType, tmdb_id: u32) -> bool {
        let row = self.row_of(media_type, tmdb_id);
        row.and_then(|row| self.kid_veto.get(row)).copied().unwrap_or(false)
    }

    pub fn maturity_ratings(
        &self,
        media_type: den_index::MediaType,
        tmdb_id: u32,
    ) -> &[PublicMaturityRating] {
        self.row_of(media_type, tmdb_id)
            .and_then(|row| self.maturity_ratings.get(row))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    #[cfg(test)]
    pub fn minimum_age_view_builds(&self) -> usize {
        self.minimum_age_view_builds.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn minimum_age_lookups(&self) -> usize {
        self.minimum_age_lookups.load(Ordering::Relaxed)
    }

    /// Read every section the serving path needs, once, so a store that is missing one fails at LOAD
    /// rather than on the first request that happens to want it.
    ///
    /// Atlas's previous failure mode was the opposite: a facts file that would not parse was discovered
    /// per-feature, so `/recommend`, people search and `imdbId` went quiet one at a time while `/health`
    /// stayed green. A store either has what serving needs or it is not a store we can serve.
    /// `agg` so the rail's own constructor can be the thing that is checked — see below.
    pub fn check(&self, agg: &den_index::RailAggregates) -> Result<(), StoreError> {
        let view = self.view();
        view.strings()?;
        // Everything the rail's facets read, checked by BUILDING the rail's view of the store rather than
        // by a second list of section names. The first version of this function listed `makers`, `cast`
        // and `genres` and none of the nouls; `SeedFacets::nouls` swallowed a read error and returned empty, so a
        // store missing them dropped the W_NOUL = 1.60 term on every request with no log line and no
        // health signal. Replacing the list with the constructor is what stops that recurring: there is
        // now no way to add a column the rail needs and forget to require it here.
        //
        // Authorship (`SeedAuthorship`, the credit lists) is not required: the rail ranks without it, as it
        // always has when the credits would not read, and the facts' own load reports their absence.
        //
        // The media type is immaterial — it only packs the search key — so movie stands for both.
        den_index::SeedFacets::new(&view, agg, den_index::MediaType::Movie)?;
        // `SeedAuthorship` reads Jev's scores per request and its caller drops the whole authorship on an
        // error, so a malformed Jev section must fail here instead of silently unweighting every maker.
        view.jev_more_like()?;
        // You Might Also Like reads the fan picks per request and falls back to the affinity row on an
        // error, so a malformed section must fail here instead of silently serving the old row.
        view.fan_picks()?;
        // `/index/title` names a title the store has no row for from these, per request, and answers it as
        // unknown on an error, so a malformed section must fail here instead of silently naming nothing.
        view.wikidata_names()?;
        // Kid filtering is a serving invariant, not an optional enhancement. `open` already validated and
        // retained the entire column, before this broader serving check builds.
        Ok(())
    }
}

fn kid_audience_rows(view: &Store<'_>, rows: usize) -> Box<[(bool, bool)]> {
    let empty = || vec![(false, false); rows].into_boxed_slice();
    let (Ok(cells), Ok(names), Ok(strings)) =
        (view.column::<u8>("audience"), view.column::<u32>("audience_names"), view.strings())
    else {
        return empty();
    };
    let width = names.len();
    if width == 0 || cells.len() != rows.saturating_mul(width) {
        return empty();
    }
    let child = names.iter().position(|&id| strings.get(id) == Some("made_for_children"));
    let teen = names.iter().position(|&id| strings.get(id) == Some("made_for_teens"));
    (0..rows)
        .map(|row| {
            let scores = &cells[row * width..(row + 1) * width];
            (
                child.and_then(|at| scores.get(at)).is_some_and(|&score| score >= 50),
                teen.and_then(|at| scores.get(at)).is_some_and(|&score| score >= 50),
            )
        })
        .collect()
}

/// What a Kid may not see unless the title is made for children. `animal_harm` is left out on purpose: it marks a
/// great many children's films.
const KID_VETO_WARNINGS: &[&str] = &["sexual_content", "graphic_violence", "drug_use", "self_harm"];

/// Per row, whether the dense `depicts` table holds a `KID_VETO_WARNINGS` axis at the `warning` filter's 0.5 floor
/// on a title not made for children. A store without the table vetoes nothing, as before the veto existed.
fn kid_veto_rows(view: &Store<'_>, audience: &[(bool, bool)]) -> Box<[bool]> {
    let rows = audience.len();
    let none = || vec![false; rows].into_boxed_slice();
    let (Ok(cells), Ok(names), Ok(strings)) =
        (view.column::<u8>("depicts"), view.column::<u32>("depicts_names"), view.strings())
    else {
        return none();
    };
    let width = names.len();
    if width == 0 || cells.len() != rows.saturating_mul(width) {
        return none();
    }
    let vetoing: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|&(_, &id)| strings.get(id).is_some_and(|name| KID_VETO_WARNINGS.contains(&name)))
        .map(|(at, _)| at)
        .collect();
    (0..rows)
        .map(|row| {
            let scores = &cells[row * width..(row + 1) * width];
            !audience[row].0 && vetoing.iter().any(|&at| scores[at] >= 50)
        })
        .collect()
}

/// The mapping, for the indexes that read their vectors from it in place (`den_index::StoreBytes`).
impl den_index::StoreBytes for MappedStore {
    fn store_bytes(&self) -> &[u8] {
        &self.map
    }
}

/// A mapped store together with the corpus-wide statistics derived from it.
///
/// The aggregates (prevalence, critique idf and means) are owned rather than borrowed, so this can hold
/// both without a self-referential type: they are computed once, here, by scanning the store, because
/// each is a property of the whole corpus and recomputing one per request would mean scanning per
/// request.
pub struct LoadedStore {
    pub store: Arc<MappedStore>,
    pub aggregates: den_index::RailAggregates,
}

impl LoadedStore {
    /// The aggregates over a store this process already verified, and proof the rail can read it.
    pub fn of(store: Arc<MappedStore>) -> Result<Self, String> {
        // The aggregates first: `check` proves the rail can be built, and the rail borrows them.
        let aggregates = den_index::RailAggregates::build(&store.view())?;
        store.check(&aggregates).map_err(|e| format!("{}: {e}", store.path().display()))?;
        Ok(Self { store, aggregates })
    }

    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::of(Arc::new(MappedStore::open(path)?))
    }

    pub fn view(&self) -> Store<'_> {
        self.store.view()
    }
}

/// den-spec's three-title store fixture, for every test in this crate that reads a real store.
///
/// `None` means SKIP, and it is returned in exactly one case: `DEN_SPEC_OPTIONAL=1`, set on purpose by
/// someone who knows their checkout has no den-spec. Absent without it, this panics.
///
/// It used to be two copies of a `path.is_file().then_some(path)`, both resolving den-spec as
/// `../../den-spec` — one level too far up from `den-atlas/`, so it landed on `~/Projects/den-spec`,
/// which does not exist. Every test built on the fixture returned before its first assertion and
/// reported a pass. A contract test that cannot find its contract has verified nothing, and the only
/// way a test can say so is to fail.
#[cfg(test)]
pub(crate) fn spec_fixture() -> Option<std::path::PathBuf> {
    spec_vectors("store-v5.store")
}

/// A file under den-spec's `vectors/`, with `spec_fixture`'s rule for when it is absent. `store-v1.store`
/// is the frozen last store-v1 output, for the tests that an old store is still read.
#[cfg(test)]
pub(crate) fn spec_vectors(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var("DEN_SPEC_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../den-spec"))
        .join("vectors")
        .join(name);
    if path.is_file() {
        return Some(path);
    }
    // `== "1"`, not `is_ok()`. Any-value-skips means `DEN_SPEC_OPTIONAL=0`, set by someone turning
    // skipping OFF, silently turns it on — the exact failure this helper exists to stop.
    if std::env::var("DEN_SPEC_OPTIONAL").as_deref() == Ok("1") {
        eprintln!("SKIP: den-spec absent and DEN_SPEC_OPTIONAL=1");
        return None;
    }
    panic!(
        "{} not found — these tests check den-atlas against the store contract and cannot do so \
         without it. Check out den-spec beside this repo, set DEN_SPEC_DIR, or set DEN_SPEC_OPTIONAL=1 \
         to skip deliberately.",
        path.display()
    )
}

/// Writes a current-format store file from test data.
///
/// The store is the only artifact the serving path reads, so every test that needs a dataset needs one
/// written — the route fixture's twelve titles, and the one-row stores `dataset.rs` hangs its manifest
/// tests on. den-spec's `vectors/store-v3.store` cannot stand in: it describes three titles of its own,
/// and rewriting the route tests around them would throw away a fixture built to exercise this server
/// (twelve rows so search's z-score floor has a distribution, four drawable cards, a label with a slash).
///
/// This is a SECOND implementation of the layout — den-dataset's `build_store.py` is the real writer —
/// and den-spec argues against exactly that, because a fixture produced by a second copy only proves the
/// copy agrees with itself. What keeps it honest is that it is checked by the reader we ship: every store
/// it writes goes through `den_store::Store::open`, which verifies the magic, the version, the endianness
/// marker, the content hash over every byte and each section's extent, and then through `MappedStore::check`.
/// A layout mistake here fails the tests rather than passing them. The store-v5 CONTRACT is still tested
/// against the real writer's output, by `maps_and_checks_the_spec_fixture` below.
#[cfg(test)]
pub(crate) mod fixture {
    use blake2::{digest::consts::U8, Blake2b, Digest};
    use std::collections::HashMap;

    const HEADER: usize = 64;
    const ENTRY: usize = 32;
    /// Every section is laid out on an 8-byte boundary — the widest element in the format — because
    /// `zerocopy` refuses a misaligned slice, and a mapping starts on a page.
    const ALIGN: usize = 8;

    /// One title, as the store holds it. `Default` so a test names only what it cares about.
    #[derive(Default, Clone)]
    pub(crate) struct Title<'a> {
        /// 0 = movie, 1 = tv. Rows are written in packed-key order whatever order these arrive in.
        pub media: u8,
        pub tmdb_id: u32,
        pub primary_genre: &'a str,
        pub animated: bool,
        /// (label, confidence in hundredths).
        pub subgenres: Vec<(&'a str, u8)>,
        pub moods: Vec<(&'a str, u8)>,
        /// The int8 vector in each space; empty means the row has none (`vec_*_has` = 0).
        pub plot: Vec<i8>,
        pub premise: Vec<i8>,
        /// (axis, value, confidence in hundredths). An axis left out is stored absent.
        pub facets: Vec<(&'a str, &'a str, u8)>,
        /// (axis, value, probability in hundredths): the tentative tier. Its two sections are written when
        /// any title has one, as a store written before the tier has neither.
        pub tentative: Vec<(&'a str, &'a str, u8)>,
        /// (title, poster path, year). Absent ⇒ no card, which is how a row with no drawable name is held.
        pub card: Option<(&'a str, Option<&'a str>, Option<i16>)>,
        pub votes: u32,
        /// The conservative public-authority minimum age; absent is encoded as `NONE_AGE`.
        pub minimum_age: Option<u8>,
        pub maturity_ratings: Vec<MaturityRating<'a>>,
        pub imdb: Option<&'a str>,
        /// (days since 1970-01-01, precision: 0 day / 1 month / 2 year).
        pub released: Option<(i32, u8)>,
        /// A series' last air date, as `released`; its two sections are written when any title has one.
        pub ended: Option<(i32, u8)>,
        pub runtime: u16,
        /// TMDB genre ids, as the store keeps them — folded by the reader, not here.
        pub genres: Vec<u32>,
        pub countries: Vec<&'a str>,
        pub languages: Vec<&'a str>,
        /// Q-ids. The store interns these into the entity table; this resolves them on the way in.
        pub makers: Vec<u32>,
        pub cast: Vec<u32>,
        /// The three credits `makers` is the union of; their sections are written when any title has one.
        pub directors: Vec<u32>,
        pub writers: Vec<u32>,
        pub creators: Vec<u32>,
        pub broadcasters: Vec<u32>,
        pub based_kind: Vec<&'a str>,
        pub alias_titles: Vec<&'a str>,
        /// Series Q-ids, most specific first — raw, not interned, as the real writer holds them.
        pub franchise: Vec<u32>,
        /// Q-ids, interned like `makers`: production companies, narrative locations, main subjects and
        /// what the title is an instance of.
        pub companies: Vec<u32>,
        pub locations: Vec<u32>,
        pub subjects: Vec<u32>,
        pub instance_of: Vec<u32>,
        /// Q-ids of the authors of the works it is adapted from, interned like `makers`; `src_authors` is
        /// written when any title has one.
        pub source_authors: Vec<u32>,
        /// (ceremony Q-id, won): the ceremonies it was recognised at. The award and ceremony sections are
        /// written when any title has one; a ceremony is named by the entity of its Q-id, else the Q-id.
        pub awards: Vec<(u32, bool)>,
        /// (axis, hundredths) in the dense `technique`, `audience` and `depicts` tables; an axis left out
        /// is 0, as the real writer stores an unanswered one.
        pub technique: Vec<(&'a str, u8)>,
        pub audience: Vec<(&'a str, u8)>,
        pub depicts: Vec<(&'a str, u8)>,
        /// Its fan picks as (media, tmdb id) in rank order; `None` for a title not asked. The three fan-pick
        /// sections are written when any title was asked.
        pub fan_picks: Option<Vec<(u8, u32)>>,
        /// Test-only curated franchise membership: (era, stable member order). All such rows form one group.
        pub curated_franchise: Option<(u32, u32)>,
        /// Test-only other-version links: (media, TMDB id, kind; 0 shared source, 1 remake).
        pub versions: Vec<(u8, u32, u8)>,
    }

    #[derive(Clone, Copy)]
    pub(crate) struct MaturityRating<'a> {
        pub authority: &'a str,
        pub authority_id: &'a str,
        pub rating: &'a str,
        pub normalized_age: Option<u8>,
        pub assessed: Option<&'a str>,
        pub runtime_minutes: Option<u16>,
        pub format: Option<&'a str>,
    }

    /// One row of the entity table: a person, a franchise, a place.
    #[derive(Clone, Default)]
    pub(crate) struct Entity<'a> {
        pub qid: u32,
        pub name: &'a str,
        pub tmdb: Option<u32>,
        pub aliases: Vec<&'a str>,
        /// A person's traits, as Q-ids of the items Wikidata names. The ten trait sections are written when any
        /// entity has one, as the real writer writes all of them or none.
        pub genders: Vec<u32>,
        pub citizenships: Vec<u32>,
        pub occupations: Vec<u32>,
        /// (days since 1970-01-01, precision: 0 day · 1 month · 2 year · 3 decade · 4 century).
        pub born: Option<(i32, u8)>,
        pub died: Option<(i32, u8)>,
        /// Where they were born, as Q-ids of the places and of their countries, and a country's ISO code.
        /// The five birthplace sections are written when any entity has one of the three.
        pub birthplaces: Vec<u32>,
        pub birthcountries: Vec<u32>,
        pub iso: Option<&'a str>,
    }

    /// One iconic studio: its own item, what a viewer calls it, and every item credited as it — Q-ids, interned
    /// into the entity table like a title's companies. The `studio_*` sections are written when any is given.
    #[derive(Clone, Default)]
    pub(crate) struct Studio<'a> {
        pub qid: u32,
        pub name: &'a str,
        pub items: Vec<u32>,
    }

    impl Entity<'_> {
        fn has_traits(&self) -> bool {
            !self.genders.is_empty()
                || !self.citizenships.is_empty()
                || !self.occupations.is_empty()
                || self.born.is_some()
                || self.died.is_some()
        }

        fn has_birthplace(&self) -> bool {
            !self.birthplaces.is_empty() || !self.birthcountries.is_empty() || self.iso.is_some()
        }
    }

    /// The string dictionary and the section table, built up section by section.
    struct Builder {
        strings: Vec<String>,
        ids: HashMap<String, u32>,
        sections: Vec<(&'static str, u32, Vec<u8>)>,
        /// Sections to leave out, so a test can write the store a LATER producer writes. Omission is
        /// the only way to cover a reader's tolerance of a dropped section, and a fixture that always
        /// writes everything quietly stops describing the artifact when the producer drops one.
        omit: &'static [&'static str],
    }

    impl Builder {
        fn intern(&mut self, text: &str) -> u32 {
            if let Some(&id) = self.ids.get(text) {
                return id;
            }
            let id = u32::try_from(self.strings.len()).expect("fixture string table");
            self.strings.push(text.to_owned());
            self.ids.insert(text.to_owned(), id);
            id
        }

        /// An optional string: absent is the sentinel, never an interned empty string, because
        /// `Strings::get` answers `None` for the sentinel and `Some("")` for the other.
        fn optional(&mut self, text: Option<&str>) -> u32 {
            text.map_or(den_store::NONE_U32, |text| self.intern(text))
        }

        fn section(&mut self, name: &'static str, width: u32, bytes: Vec<u8>) {
            if self.omit.contains(&name) {
                return;
            }
            self.sections.push((name, width, bytes));
        }

        fn u8s(&mut self, name: &'static str, values: &[u8]) {
            self.section(name, 1, values.to_vec());
        }

        fn u32s(&mut self, name: &'static str, values: &[u32]) {
            self.section(name, 4, values.iter().flat_map(|v| v.to_le_bytes()).collect());
        }

        fn u16s(&mut self, name: &'static str, values: &[u16]) {
            self.section(name, 2, values.iter().flat_map(|v| v.to_le_bytes()).collect());
        }

        fn u64s(&mut self, name: &'static str, values: &[u64]) {
            self.section(name, 8, values.iter().flat_map(|v| v.to_le_bytes()).collect());
        }

        /// The offsets half of a list on its own, for a pair whose values are `u8`.
        fn offsets(&mut self, name: &'static str, lengths: impl Iterator<Item = usize>) {
            let mut offsets: Vec<u32> = vec![0];
            for length in lengths {
                let last = *offsets.last().expect("seeded");
                offsets.push(last + u32::try_from(length).expect("fixture list"));
            }
            self.u32s(name, &offsets);
        }

        /// A `values`/`offsets` pair of u32 ids, one span per row.
        fn list(&mut self, values_name: &'static str, offsets_name: &'static str, rows: &[Vec<u32>]) {
            self.u32s(values_name, &rows.concat());
            self.offsets(offsets_name, rows.iter().map(Vec::len));
        }
    }

    /// Write `titles` (and the entities they credit) to `path` as a current-format store file.
    ///
    /// Panics on anything a fixture can simply get right — a vector of the wrong width, a title count that
    /// does not fit a `u32`. A test fixture that limped on would be describing something other than the
    /// corpus the test thinks it wrote.
    pub(crate) fn write(
        path: &std::path::Path,
        dataset_version: &str,
        dim: usize,
        titles: &[Title<'_>],
        entities: &[Entity<'_>],
    ) {
        write_omitting(path, dataset_version, dim, titles, entities, &[]);
    }

    /// `write`, with the iconic studios' sections.
    pub(crate) fn write_with_studios(
        path: &std::path::Path,
        dataset_version: &str,
        dim: usize,
        titles: &[Title<'_>],
        entities: &[Entity<'_>],
        studios: &[Studio<'_>],
    ) {
        write_all(path, dataset_version, dim, titles, entities, studios, &[]);
    }

    /// `write`, without the named sections — for a reader that must tolerate one being dropped.
    pub(crate) fn write_omitting(
        path: &std::path::Path,
        dataset_version: &str,
        dim: usize,
        titles: &[Title<'_>],
        entities: &[Entity<'_>],
        omit: &'static [&'static str],
    ) {
        write_all(path, dataset_version, dim, titles, entities, &[], omit);
    }

    fn write_all(
        path: &std::path::Path,
        dataset_version: &str,
        dim: usize,
        titles: &[Title<'_>],
        entities: &[Entity<'_>],
        studios: &[Studio<'_>],
        omit: &'static [&'static str],
    ) {
        let mut titles = titles.to_vec();
        titles.sort_by_key(|t| (u64::from(t.media) << 32) | u64::from(t.tmdb_id));
        let rows = titles.len();

        // The entity table: the entities given, then every Q-id a title credits that they do not name —
        // held by its Q-id, exactly as the real writer holds one it has no description for.
        let mut table: Vec<Entity<'_>> = entities.to_vec();
        let mut named: Vec<u32> = table.iter().map(|e| e.qid).collect();
        let mut extra: Vec<String> = Vec::new();
        for title in &titles {
            for &qid in title
                .makers
                .iter()
                .chain(&title.cast)
                .chain(&title.directors)
                .chain(&title.writers)
                .chain(&title.creators)
                .chain(&title.broadcasters)
                .chain(&title.companies)
                .chain(&title.locations)
                .chain(&title.subjects)
                .chain(&title.instance_of)
                .chain(&title.source_authors)
            {
                if !named.contains(&qid) {
                    named.push(qid);
                    extra.push(format!("Q{qid}"));
                }
            }
        }
        for entity in entities {
            for &qid in entity
                .genders
                .iter()
                .chain(&entity.citizenships)
                .chain(&entity.occupations)
                .chain(&entity.birthplaces)
                .chain(&entity.birthcountries)
            {
                if !named.contains(&qid) {
                    named.push(qid);
                    extra.push(format!("Q{qid}"));
                }
            }
        }
        for &qid in studios.iter().flat_map(|s| &s.items) {
            if !named.contains(&qid) {
                named.push(qid);
                extra.push(format!("Q{qid}"));
            }
        }
        for (qid, name) in named[table.len()..].iter().zip(&extra) {
            table.push(Entity { qid: *qid, name, ..Entity::default() });
        }
        // `ent_qid` is sorted in the real store (den-spec: "sorted, binary search"), and readers rely on it.
        table.sort_by_key(|e| e.qid);
        let named: Vec<u32> = table.iter().map(|e| e.qid).collect();
        let at = |qid: u32| -> u32 {
            u32::try_from(named.iter().position(|&q| q == qid).expect("entity")).expect("entity index")
        };

        let mut b = Builder { strings: Vec::new(), ids: HashMap::new(), sections: Vec::new(), omit };

        let keys: Vec<u64> =
            titles.iter().map(|t| (u64::from(t.media) << 32) | u64::from(t.tmdb_id)).collect();
        b.u64s("keys", &keys);

        // Labels.
        let genres: Vec<u32> = titles
            .iter()
            .map(|t| b.optional((!t.primary_genre.is_empty()).then_some(t.primary_genre)))
            .collect();
        b.u32s("primary_genre", &genres);
        b.u8s("animated", &titles.iter().map(|t| u8::from(t.animated)).collect::<Vec<u8>>());
        for (values, confidences, offsets, pick) in
            [("subgenre_v", "subgenre_c", "subgenre_o", true), ("mood_v", "mood_c", "mood_o", false)]
        {
            let rows_of: Vec<Vec<(u32, u8)>> = titles
                .iter()
                .map(|t| {
                    let labels = if pick { &t.subgenres } else { &t.moods };
                    labels.iter().map(|&(label, c)| (b.intern(label), c)).collect()
                })
                .collect();
            // Values and confidences share one offsets array, so row i owns the same span in both.
            let ids: Vec<Vec<u32>> =
                rows_of.iter().map(|row| row.iter().map(|&(id, _)| id).collect()).collect();
            b.list(values, offsets, &ids);
            b.u8s(
                confidences,
                &rows_of.iter().flat_map(|row| row.iter().map(|&(_, c)| c)).collect::<Vec<u8>>(),
            );
        }

        // The two vector matrices. A row with no vector is written as zeros with its `_has` byte clear,
        // which is what the real writer does and what `from_store_space` drops.
        for (name, has_name, pick) in
            [("vec_plot", "vec_plot_has", true), ("vec_premise", "vec_premise_has", false)]
        {
            let mut values: Vec<u8> = Vec::with_capacity(rows * dim);
            let mut has: Vec<u8> = Vec::with_capacity(rows);
            for title in &titles {
                let vector = if pick { &title.plot } else { &title.premise };
                assert!(vector.is_empty() || vector.len() == dim, "fixture vector is not {dim} wide");
                values.extend(vector.iter().map(|&v| v as u8));
                values.resize(values.len() + dim - vector.len(), 0);
                has.push(u8::from(!vector.is_empty()));
            }
            b.u8s(name, &values);
            b.u8s(has_name, &has);
        }

        // The twelve facet axes, in the order `facet_v`/`facet_c` store them.
        let mut facet_v: Vec<u32> = Vec::with_capacity(rows * den_store::FACET_AXES.len());
        let mut facet_c: Vec<u8> = Vec::with_capacity(rows * den_store::FACET_AXES.len());
        for title in &titles {
            for axis in den_store::FACET_AXES {
                match title.facets.iter().find(|(name, _, _)| *name == axis) {
                    Some(&(_, value, confidence)) => {
                        let id = b.intern(value);
                        facet_v.push(id);
                        facet_c.push(confidence);
                    }
                    None => {
                        facet_v.push(den_store::NONE_U32);
                        facet_c.push(0);
                    }
                }
            }
        }
        b.u32s("facet_v", &facet_v);
        b.u8s("facet_c", &facet_c);
        if titles.iter().any(|t| !t.tentative.is_empty()) {
            let mut facet_tv: Vec<u32> = Vec::with_capacity(rows * den_store::FACET_AXES.len());
            let mut facet_tp: Vec<u8> = Vec::with_capacity(rows * den_store::FACET_AXES.len());
            for title in &titles {
                for axis in den_store::FACET_AXES {
                    match title.tentative.iter().find(|(name, _, _)| *name == axis) {
                        Some(&(_, value, probability)) => {
                            facet_tv.push(b.intern(value));
                            facet_tp.push(probability);
                        }
                        None => {
                            facet_tv.push(den_store::NONE_U32);
                            facet_tp.push(0);
                        }
                    }
                }
            }
            b.u32s("facet_tv", &facet_tv);
            b.u8s("facet_tp", &facet_tp);
        }

        // Cards and votes.
        let card_title: Vec<u32> =
            titles.iter().map(|t| b.optional(t.card.map(|(title, _, _)| title))).collect();
        let card_poster: Vec<u32> =
            titles.iter().map(|t| b.optional(t.card.and_then(|(_, poster, _)| poster))).collect();
        b.u32s("card_title", &card_title);
        b.u32s("card_poster", &card_poster);
        b.section(
            "card_year",
            2,
            titles
                .iter()
                .flat_map(|t| t.card.and_then(|(_, _, y)| y).unwrap_or(den_store::NONE_I16).to_le_bytes())
                .collect(),
        );
        b.u32s("votes", &titles.iter().map(|t| t.votes).collect::<Vec<u32>>());
        b.u8s(
            "minimum_age",
            &titles.iter().map(|t| t.minimum_age.unwrap_or(den_store::NONE_AGE)).collect::<Vec<u8>>(),
        );
        let observations: Vec<Vec<MaturityRating<'_>>> = titles
            .iter()
            .map(|title| {
                if !title.maturity_ratings.is_empty() {
                    title.maturity_ratings.clone()
                } else {
                    title
                        .minimum_age
                        .map(|age| {
                            vec![MaturityRating {
                                authority: "fixture-authority",
                                authority_id: "fixture-id",
                                rating: "fixture-rating",
                                normalized_age: Some(age),
                                assessed: None,
                                runtime_minutes: None,
                                format: None,
                            }]
                        })
                        .unwrap_or_default()
                }
            })
            .collect();
        b.offsets("mat_o", observations.iter().map(Vec::len));
        let authority =
            observations.iter().flatten().map(|rating| b.intern(rating.authority)).collect::<Vec<_>>();
        let authority_id =
            observations.iter().flatten().map(|rating| b.intern(rating.authority_id)).collect::<Vec<_>>();
        let raw = observations.iter().flatten().map(|rating| b.intern(rating.rating)).collect::<Vec<_>>();
        let assessed =
            observations.iter().flatten().map(|rating| b.optional(rating.assessed)).collect::<Vec<_>>();
        let formats =
            observations.iter().flatten().map(|rating| b.optional(rating.format)).collect::<Vec<_>>();
        b.u32s("mat_auth", &authority);
        b.u32s("mat_authid", &authority_id);
        b.u32s("mat_raw", &raw);
        b.u32s("mat_assess", &assessed);
        b.u32s("mat_format", &formats);
        b.u8s(
            "mat_age",
            &observations
                .iter()
                .flatten()
                .map(|rating| rating.normalized_age.unwrap_or(den_store::NONE_AGE))
                .collect::<Vec<_>>(),
        );
        b.u16s(
            "mat_runtime",
            &observations
                .iter()
                .flatten()
                .map(|rating| rating.runtime_minutes.unwrap_or(0))
                .collect::<Vec<_>>(),
        );

        // The facts.
        let imdb: Vec<u32> = titles.iter().map(|t| b.optional(t.imdb)).collect();
        b.u32s("imdb", &imdb);
        b.section(
            "released",
            4,
            titles.iter().flat_map(|t| t.released.map_or(i32::MIN, |(d, _)| d).to_le_bytes()).collect(),
        );
        b.u8s("released_prec", &titles.iter().map(|t| t.released.map_or(0, |(_, p)| p)).collect::<Vec<u8>>());
        if titles.iter().any(|t| t.ended.is_some()) {
            b.section(
                "ended",
                4,
                titles.iter().flat_map(|t| t.ended.map_or(i32::MIN, |(d, _)| d).to_le_bytes()).collect(),
            );
            b.u8s(
                "ended_prec",
                &titles.iter().map(|t| t.ended.map_or(0xFF, |(_, p)| p)).collect::<Vec<u8>>(),
            );
        }
        b.section("runtime", 2, titles.iter().flat_map(|t| t.runtime.to_le_bytes()).collect());
        let franchise_rows: Vec<Vec<u32>> = titles.iter().map(|t| t.franchise.clone()).collect();
        b.list("franchise_v", "franchise_o", &franchise_rows);
        let genre_rows: Vec<Vec<u32>> = titles.iter().map(|t| t.genres.clone()).collect();
        b.list("genres_v", "genres_o", &genre_rows);
        for (values, offsets, pick) in [
            ("countries_v", "countries_o", 0),
            ("languages_v", "languages_o", 1),
            ("based_kind_v", "based_kind_o", 2),
            ("alias_titles_v", "alias_titles_o", 3),
        ] {
            let rows_of: Vec<Vec<u32>> = titles
                .iter()
                .map(|t| {
                    let texts = match pick {
                        0 => &t.countries,
                        1 => &t.languages,
                        2 => &t.based_kind,
                        _ => &t.alias_titles,
                    };
                    texts.iter().map(|text| b.intern(text)).collect()
                })
                .collect();
            b.list(values, offsets, &rows_of);
        }
        for (values, offsets, pick) in [
            ("makers_v", "makers_o", 0),
            ("cast_v", "cast_o", 1),
            ("broadcasters_v", "broadcasters_o", 2),
            ("companies_v", "companies_o", 3),
            ("locations_v", "locations_o", 4),
            ("subjects_v", "subjects_o", 5),
            ("instance_of_v", "instance_of_o", 6),
        ] {
            let rows_of: Vec<Vec<u32>> = titles
                .iter()
                .map(|t| {
                    let qids = match pick {
                        0 => &t.makers,
                        1 => &t.cast,
                        2 => &t.broadcasters,
                        3 => &t.companies,
                        4 => &t.locations,
                        5 => &t.subjects,
                        _ => &t.instance_of,
                    };
                    qids.iter().map(|&qid| at(qid)).collect()
                })
                .collect();
            b.list(values, offsets, &rows_of);
        }
        if titles.iter().any(|t| !t.directors.is_empty() || !t.writers.is_empty() || !t.creators.is_empty()) {
            for (values, offsets, pick) in [
                ("directors_v", "directors_o", 0),
                ("writers_v", "writers_o", 1),
                ("creators_v", "creators_o", 2),
            ] {
                let rows_of: Vec<Vec<u32>> = titles
                    .iter()
                    .map(|t| {
                        let qids = match pick {
                            0 => &t.directors,
                            1 => &t.writers,
                            _ => &t.creators,
                        };
                        qids.iter().map(|&qid| at(qid)).collect()
                    })
                    .collect();
                b.list(values, offsets, &rows_of);
            }
        }

        if titles.iter().any(|t| !t.source_authors.is_empty()) {
            let rows_of: Vec<Vec<u32>> =
                titles.iter().map(|t| t.source_authors.iter().map(|&qid| at(qid)).collect()).collect();
            b.list("src_authors_v", "src_authors_o", &rows_of);
        }

        if titles.iter().any(|t| !t.awards.is_empty()) {
            let mut ceremonies: Vec<u32> = titles.iter().flat_map(|t| t.awards.iter().map(|a| a.0)).collect();
            ceremonies.sort_unstable();
            ceremonies.dedup();
            b.u32s("ceremony_qid", &ceremonies);
            let names: Vec<u32> = ceremonies
                .iter()
                .map(|&qid| {
                    let name = entities.iter().find(|e| e.qid == qid).map(|e| e.name.to_owned());
                    b.intern(&name.unwrap_or_else(|| format!("Q{qid}")))
                })
                .collect();
            b.u32s("ceremony_name", &names);
            // One entry per ceremony per title, in ceremony-table order, as the writer holds them.
            let rows_of: Vec<Vec<(u32, u8)>> = titles
                .iter()
                .map(|t| {
                    let mut row: Vec<(u32, u8)> = t
                        .awards
                        .iter()
                        .map(|&(qid, won)| {
                            (ceremonies.binary_search(&qid).expect("ceremony") as u32, u8::from(won))
                        })
                        .collect();
                    row.sort_unstable();
                    row
                })
                .collect();
            let ids: Vec<Vec<u32>> = rows_of.iter().map(|r| r.iter().map(|a| a.0).collect()).collect();
            b.list("award_v", "award_o", &ids);
            b.u8s("award_w", &rows_of.iter().flat_map(|r| r.iter().map(|a| a.1)).collect::<Vec<u8>>());
        }

        // The dense tables the filters read: each axis a column, every row carrying every axis.
        for (table, names_section, pick) in [
            ("technique", "technique_names", 0),
            ("audience", "audience_names", 1),
            ("depicts", "depicts_names", 2),
        ] {
            let of = |t: &Title<'_>| -> Vec<(String, u8)> {
                let row = match pick {
                    0 => &t.technique,
                    1 => &t.audience,
                    _ => &t.depicts,
                };
                row.iter().map(|&(axis, v)| (axis.to_owned(), v)).collect()
            };
            let mut axes: Vec<String> =
                titles.iter().flat_map(|t| of(t).into_iter().map(|(a, _)| a)).collect();
            axes.sort_unstable();
            axes.dedup();
            let cells: Vec<u8> = titles
                .iter()
                .flat_map(|t| {
                    let row = of(t);
                    axes.iter()
                        .map(|axis| row.iter().find(|(a, _)| a == axis).map_or(0, |&(_, v)| v))
                        .collect::<Vec<u8>>()
                })
                .collect();
            b.u8s(table, &cells);
            let ids: Vec<u32> = axes.iter().map(|axis| b.intern(axis)).collect();
            b.u32s(names_section, &ids);
        }

        // The entity table. Its lists are keyed by entity, not by title row.
        b.u32s("ent_qid", &table.iter().map(|e| e.qid).collect::<Vec<u32>>());
        let ent_name: Vec<u32> = table.iter().map(|e| b.intern(e.name)).collect();
        b.u32s("ent_name", &ent_name);
        b.u32s(
            "ent_tmdb",
            &table.iter().map(|e| e.tmdb.unwrap_or(den_store::NONE_U32)).collect::<Vec<u32>>(),
        );
        let aliases: Vec<Vec<u32>> =
            table.iter().map(|e| e.aliases.iter().map(|a| b.intern(a)).collect()).collect();
        b.list("ent_alias_v", "ent_alias_o", &aliases);
        if table.iter().any(Entity::has_traits) {
            for (values, offsets, pick) in [
                ("ent_gender_v", "ent_gender_o", 0),
                ("ent_citizen_v", "ent_citizen_o", 1),
                ("ent_occupation_v", "ent_occupation_o", 2),
            ] {
                let rows_of: Vec<Vec<u32>> = table
                    .iter()
                    .map(|e| {
                        let qids = match pick {
                            0 => &e.genders,
                            1 => &e.citizenships,
                            _ => &e.occupations,
                        };
                        qids.iter().map(|&qid| at(qid)).collect()
                    })
                    .collect();
                b.list(values, offsets, &rows_of);
            }
            for (days, precision, pick) in
                [("ent_born", "ent_born_prec", true), ("ent_died", "ent_died_prec", false)]
            {
                let dates: Vec<Option<(i32, u8)>> =
                    table.iter().map(|e| if pick { e.born } else { e.died }).collect();
                b.section(
                    days,
                    4,
                    dates.iter().flat_map(|d| d.map_or(i32::MIN, |(d, _)| d).to_le_bytes()).collect(),
                );
                b.u8s(precision, &dates.iter().map(|d| d.map_or(0xFF, |(_, p)| p)).collect::<Vec<u8>>());
            }
        }

        if table.iter().any(Entity::has_birthplace) {
            for (values, offsets, pick) in
                [("ent_bplace_v", "ent_bplace_o", true), ("ent_bcountry_v", "ent_bcountry_o", false)]
            {
                let rows_of: Vec<Vec<u32>> = table
                    .iter()
                    .map(|e| {
                        let qids = if pick { &e.birthplaces } else { &e.birthcountries };
                        qids.iter().map(|&qid| at(qid)).collect()
                    })
                    .collect();
                b.list(values, offsets, &rows_of);
            }
            let iso: Vec<u32> = table.iter().map(|e| b.optional(e.iso)).collect();
            b.u32s("ent_iso", &iso);
        }

        // The iconic studios, sorted by their own item as den-spec has them; keyed by studio, not by title row.
        if !studios.is_empty() {
            let mut studios = studios.to_vec();
            studios.sort_by_key(|s| s.qid);
            b.u32s("studio_qid", &studios.iter().map(|s| s.qid).collect::<Vec<u32>>());
            let names: Vec<u32> = studios.iter().map(|s| b.intern(s.name)).collect();
            b.u32s("studio_name", &names);
            let items: Vec<Vec<u32>> =
                studios.iter().map(|s| s.items.iter().map(|&qid| at(qid)).collect()).collect();
            b.list("studio_ent_v", "studio_ent_o", &items);
        }

        if titles.iter().any(|t| t.fan_picks.is_some()) {
            let row_of = |&(media, id): &(u8, u32)| -> u32 {
                let key = (u64::from(media) << 32) | u64::from(id);
                u32::try_from(keys.iter().position(|&k| k == key).expect("a fan pick is a fixture title"))
                    .expect("fixture row")
            };
            let rows_of: Vec<Vec<u32>> =
                titles.iter().map(|t| t.fan_picks.iter().flatten().map(row_of).collect()).collect();
            b.list("fan_picks_v", "fan_picks_o", &rows_of);
            b.u8s(
                "fan_picks_a",
                &titles.iter().map(|t| u8::from(t.fan_picks.is_some())).collect::<Vec<u8>>(),
            );
        }

        let row_of = |media: u8, id: u32| -> u32 {
            let key = (u64::from(media) << 32) | u64::from(id);
            u32::try_from(keys.iter().position(|&held| held == key).expect("a linked fixture title"))
                .expect("fixture row")
        };
        if titles.iter().any(|t| !t.versions.is_empty()) {
            let version_rows: Vec<Vec<u32>> = titles
                .iter()
                .map(|title| title.versions.iter().map(|&(media, id, _)| row_of(media, id)).collect())
                .collect();
            let version_kinds: Vec<u8> =
                titles.iter().flat_map(|title| title.versions.iter().map(|&(_, _, kind)| kind)).collect();
            b.list("versions_v", "versions_o", &version_rows);
            b.u8s("versions_k", &version_kinds);
        }
        if titles.iter().any(|t| t.curated_franchise.is_some()) {
            let members: Vec<(u32, u32, u32)> = titles
                .iter()
                .enumerate()
                .filter_map(|(row, title)| {
                    title.curated_franchise.map(|(era, order)| (row as u32, era, order))
                })
                .collect();
            b.u32s(
                "fr_primary",
                &titles
                    .iter()
                    .map(|title| title.curated_franchise.map_or(den_store::NONE_U32, |_| 0))
                    .collect::<Vec<_>>(),
            );
            let id = b.intern("fixture-franchise");
            let name = b.intern("Fixture franchise");
            let source = b.intern("den-dataset-public");
            let era_id = b.intern("fixture-era");
            let era_name = b.intern("Fixture era");
            b.u32s("fr_id", &[id]);
            b.u32s("fr_name", &[name]);
            b.u8s("fr_conf", &[100]);
            b.u32s("fr_source", &[source]);
            b.u32s("fr_umb_id", &vec![den_store::NONE_U32; rows]);
            b.u32s("fr_umb_name", &vec![den_store::NONE_U32; rows]);
            b.u32s("fr_era_id", &[era_id]);
            b.u32s("fr_era_name", &[era_name]);
            b.u32s("fr_era_order", &[0]);
            b.u32s("fr_era_o", &[0, 1]);
            b.u32s("fr_mem_row", &members.iter().map(|m| m.0).collect::<Vec<_>>());
            b.u32s("fr_mem_era", &members.iter().map(|m| m.1).collect::<Vec<_>>());
            b.u32s("fr_mem_order", &members.iter().map(|m| m.2).collect::<Vec<_>>());
            b.u32s("fr_mem_o", &[0, members.len() as u32]);
        }

        // The rail's own columns. The fixture declares no critique axis and no noul, so the pooled scorer
        // reads the facets and the authorship alone — the terms these route tests are about.
        b.u32s("critique_names", &[]);
        b.u8s("critique", &[]);
        b.u8s("world", &vec![0u8; rows]);
        b.u32s("noul_names", &[]);
        b.u8s("noul_k_v", &[]);
        b.offsets("noul_k_o", std::iter::repeat_n(0, rows));
        b.u8s("noul_v_v", &[]);
        b.offsets("noul_v_o", std::iter::repeat_n(0, rows));

        // The string dictionary last, so every `intern` above is in it.
        let mut blob: Vec<u8> = Vec::new();
        let mut offsets: Vec<u32> = vec![0];
        for text in &b.strings {
            blob.extend_from_slice(text.as_bytes());
            offsets.push(u32::try_from(blob.len()).expect("fixture string blob"));
        }
        b.section("strings", 1, blob);
        b.u32s("str_off", &offsets);

        std::fs::write(path, assemble(dataset_version, rows, &b.sections)).expect("write the fixture store");
    }

    /// Header, section table, then the sections — each on an 8-byte boundary — and the content hash over
    /// everything past the header.
    fn assemble(dataset_version: &str, rows: usize, sections: &[(&'static str, u32, Vec<u8>)]) -> Vec<u8> {
        let table_end = HEADER + sections.len() * ENTRY;
        let mut body_at = table_end.next_multiple_of(ALIGN);
        let mut out = vec![0u8; body_at];
        let mut table = Vec::with_capacity(sections.len() * ENTRY);
        for (name, width, bytes) in sections {
            let mut entry = [0u8; ENTRY];
            let name = name.as_bytes();
            assert!(name.len() <= 16, "section name {name:?} does not fit");
            entry[..name.len()].copy_from_slice(name);
            entry[16..24].copy_from_slice(&(body_at as u64).to_le_bytes());
            entry[24..28].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            entry[28..32].copy_from_slice(&width.to_le_bytes());
            table.extend_from_slice(&entry);
            out.extend_from_slice(bytes);
            body_at = out.len().next_multiple_of(ALIGN);
            out.resize(body_at, 0);
        }
        out[HEADER..table_end].copy_from_slice(&table);

        out[..8].copy_from_slice(b"DENSTOR1");
        out[8..12].copy_from_slice(&den_store::FORMAT_VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&0x0102_0304u32.to_le_bytes());
        out[24..28].copy_from_slice(&(sections.len() as u32).to_le_bytes());
        out[28..32].copy_from_slice(&(rows as u32).to_le_bytes());
        let version = dataset_version.as_bytes();
        assert!(version.len() <= 16, "datasetVersion does not fit the header");
        out[32..32 + version.len()].copy_from_slice(version);
        let digest = blake2b64(&out[HEADER..]);
        out[16..24].copy_from_slice(&digest.to_le_bytes());
        out
    }

    /// The writer's `hashlib.blake2b(payload, digest_size=8)`, read little-endian.
    fn blake2b64(body: &[u8]) -> u64 {
        u64::from_le_bytes(Blake2b::<U8>::digest(body).into())
    }

    /// Blake2 0.11 moved variable output size to a compile-time parameter. Keep the store header's exact
    /// eight digest bytes (sixteen hex digits), rather than truncating Blake2b-512 — a different function.
    /// These are Python `hashlib.blake2b(..., digest_size=8)` vectors, which is what the real writer uses.
    #[test]
    fn content_hash_matches_the_python_writer() {
        assert_eq!(blake2b64(b""), 0xb4b2_7974_57a0_a6e4);
        assert_eq!(blake2b64(b"den-store fixture hash compatibility"), 0xcf07_0a90_2822_9f41);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::spec_fixture as fixture;

    /// The shipped corpus is about 48k rows. One eligibility lookup per candidate must remain logarithmic in
    /// keys plus O(1) in ages: rebuilding den-store's validated age view here would scan 1.6 billion bytes.
    #[test]
    fn minimum_age_view_is_built_once_at_corpus_scale() {
        use den_index::MediaType::Movie;

        const ROWS: u32 = 40_001;
        let dir = std::env::temp_dir().join(format!("den-atlas-age-scale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let titles: Vec<crate::store::fixture::Title<'_>> = (1..=ROWS)
            .map(|tmdb_id| crate::store::fixture::Title {
                media: 0,
                tmdb_id,
                primary_genre: "Drama",
                minimum_age: Some((tmdb_id % 19) as u8),
                ..crate::store::fixture::Title::default()
            })
            .collect();
        let path = dir.join("corpus.store");
        crate::store::fixture::write(&path, "age-scale", 3, &titles, &[]);
        let store = MappedStore::open(&path).expect("the corpus-scale store maps");
        assert_eq!(store.minimum_age_view_builds(), 1);

        let started = std::time::Instant::now();
        for tmdb_id in 1..=ROWS {
            assert_eq!(store.minimum_age(Movie, tmdb_id), Some((tmdb_id % 19) as u8));
        }
        assert_eq!(
            store.minimum_age_view_builds(),
            1,
            "candidate access must not rebuild the validated view"
        );
        assert_eq!(store.minimum_age_lookups(), ROWS as usize);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{ROWS} indexed maturity lookups took {:?}",
            started.elapsed()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The real store, when a dataset happens to be on this machine. Opt-in via `DEN_STORE`, because the
    /// fixture proves the format and only a real store proves the scale: 131 MB, 89 sections, 47,618 rows,
    /// and a content hash over every byte of it.
    #[test]
    fn maps_a_real_store_when_one_is_present() {
        let Ok(path) = std::env::var("DEN_STORE") else {
            eprintln!("SKIP: set DEN_STORE to a real den-<ver>.store to exercise this");
            return;
        };
        let store = MappedStore::open(std::path::Path::new(&path)).expect("the store maps");
        assert!(store.rows() > 40_000, "a real store has the corpus in it, got {}", store.rows());
        let agg = den_index::RailAggregates::build(&store.view()).expect("aggregates");
        store.check(&agg).expect("every section serving needs");

        // The mapping is lazy, so reading a column is what proves the offsets address real pages.
        let view = store.view();
        let keys = view.per_row::<u64>("keys").expect("keys");
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "keys ascend");
        let strings = view.strings().expect("strings");
        let titles = view.per_row::<u32>("card_title").expect("card_title");
        let named = titles.iter().filter(|&&id| strings.get(id).is_some()).count();
        assert!(named > store.rows() / 2, "most rows should resolve a title, got {named}");
    }

    #[test]
    fn maps_and_checks_the_spec_fixture() {
        let Some(path) = fixture() else {
            eprintln!("SKIP: den-spec/vectors/store-v5.store not found");
            return;
        };
        let store = MappedStore::open(&path).expect("the fixture maps");
        assert_eq!(store.dataset_version(), "fixture");
        assert_eq!(store.rows(), 3);
        let agg = den_index::RailAggregates::build(&store.view()).expect("aggregates");
        store.check(&agg).expect("the fixture has every section serving needs");
        let ages = store.view().minimum_ages().expect("minimum ages");
        assert_eq!(ages.get(den_store::Row(0)), Some(13));
        assert_eq!(ages.get(den_store::Row(1)), None);
        assert_eq!(ages.get(den_store::Row(2)), Some(7));
        assert_eq!(
            store.maturity_ratings(den_index::MediaType::Movie, 1),
            &[PublicMaturityRating {
                authority: "MCC Québec".to_owned(),
                authority_id: "qc:1".to_owned(),
                rating: "13+".to_owned(),
                normalized_age: Some(13),
                assessed: Some("2025-03-02".to_owned()),
                runtime_minutes: Some(101),
                format: Some("cinema".to_owned()),
            }]
        );
        assert_eq!(
            store.maturity_ratings(den_index::MediaType::Movie, 2)[0].normalized_age,
            None,
            "an official label remains visible even when it cannot be normalized"
        );
    }

    // The rail's column reads (`den_index::SeedFacets`), against den-spec's three-title fixture. These
    // exist because the first version of the rail had none, and that is exactly what let three thresholds
    // quietly change the ranking: the store still loaded, every row still returned twelve facets, and the
    // numbers were simply different. They sit here, beside the loader, because this is where the fixture
    // is found; `spec_fixture` fails rather than returns `None` when den-spec is absent, so they cannot go
    // back to reporting a pass over a store they never opened.

    fn rail_fixture() -> Option<LoadedStore> {
        fixture().map(|path| LoadedStore::open(&path).expect("the fixture loads"))
    }

    fn seed(loaded: &LoadedStore, media: den_index::MediaType) -> den_index::SeedFacets<'_> {
        den_index::SeedFacets::new(&loaded.view(), &loaded.aggregates, media)
            .expect("the fixture carries every column the rail reads")
    }

    const MOVIE_1: den_index::Key = (den_index::MediaType::Movie, 1);
    const MOVIE_2: den_index::Key = (den_index::MediaType::Movie, 2);

    fn axis(name: &str) -> den_index::Axis {
        den_store::FACET_AXES.iter().position(|a| *a == name).unwrap() as den_index::Axis
    }

    /// The fixture's `movie:1` answers `era` and `tone`, and DECLINES `pacing`. A declined axis must be
    /// absent, not a value: a scorer that counted `does-not-apply` as agreement would pair every
    /// declining title with every other.
    #[test]
    fn facets_carry_confidence_and_declines_are_absent() {
        use den_index::Facets as _;
        let Some(loaded) = rail_fixture() else { return };
        let facets = seed(&loaded, den_index::MediaType::Movie).facets(MOVIE_1);
        let (_, _, conf) = facets.iter().find(|(a, _, _)| *a == axis("era")).expect("era is answered");
        assert!((conf - 0.96).abs() < 1e-9, "confidence is hundredths, got {conf}");
        assert!(!facets.iter().any(|(a, _, _)| *a == axis("pacing")), "a declined axis must not appear");
    }

    /// Prevalence is per media type and per axis. With one movie answering `era`, that value's
    /// prevalence among movies is 1 of 2 movie rows.
    #[test]
    fn prevalence_is_scoped_to_one_media_type() {
        use den_index::Facets as _;
        let Some(loaded) = rail_fixture() else { return };
        let movies = seed(&loaded, den_index::MediaType::Movie);
        let era = axis("era");
        let (_, value, _) = movies.facets(MOVIE_1).into_iter().find(|(a, _, _)| *a == era).unwrap();

        assert!((movies.prevalence(era, value) - 0.5).abs() < 1e-9, "1 of 2 movie rows");
        // The same value id, asked of the other media type, must not read the movie statistic.
        assert!((seed(&loaded, den_index::MediaType::Tv).prevalence(era, value) - 1.0).abs() < 1e-9);
    }

    /// The floors the rail re-applies. `movie:1` holds `theme__vampire` at 0.25 (kept) and the fixture
    /// gives it a `world` of 0.25 from that; a value below the world floor must read as 0.
    #[test]
    fn nouls_and_world_are_floored() {
        use den_index::Facets as _;
        let Some(loaded) = rail_fixture() else { return };
        let movies = seed(&loaded, den_index::MediaType::Movie);

        let floors = den_index::SimilarParams::default();
        assert!(
            movies.nouls(MOVIE_1).iter().all(|(_, p)| *p >= floors.noul_floor),
            "every noul clears the floor"
        );
        let world = movies.world(MOVIE_1);
        assert!(world == 0.0 || world >= floors.world_floor, "world is floored, got {world}");
        // A row with nothing at all reads as zero distance, not as a missing value.
        assert_eq!(movies.world(MOVIE_2), 0.0);
    }

    #[test]
    fn structural_profiles_distinguish_unknown_and_nominate_by_agreement() {
        use den_index::Facets as _;
        let Some(loaded) = rail_fixture() else { return };
        let movies = seed(&loaded, den_index::MediaType::Movie);

        let profile = movies.structural(MOVIE_1).expect("movie:1 has an answered structural profile");
        assert_eq!(profile.len(), 18);
        assert_eq!(movies.structural(MOVIE_2), None, "facts-only is unknown, not eighteen zeroes");
        assert_eq!(
            movies.structural_nominate(MOVIE_1, 20),
            vec![(den_index::MediaType::Tv, 10)],
            "only the other answered fixture title can be nominated"
        );
        assert!(
            movies.structural_affinity(MOVIE_1, 20, false).is_empty(),
            "an own-type affinity row cannot borrow the only answered series"
        );
        assert_eq!(
            movies.structural_affinity(MOVIE_1, 20, true),
            vec![(den_index::MediaType::Tv, 10)],
            "the affinity order can mix types when its caller asks"
        );
    }

    /// "Unknown is not none." A row with no critique must return NOTHING, so the cosine term is skipped
    /// — not a negated mean vector that scores a real, usually negative, similarity.
    #[test]
    fn a_row_without_critique_returns_nothing() {
        use den_index::Facets as _;
        let Some(loaded) = rail_fixture() else { return };
        let movies = seed(&loaded, den_index::MediaType::Movie);

        assert!(!movies.critique(MOVIE_1).is_empty(), "movie:1 argues about something");
        assert!(movies.critique_raw(MOVIE_2).is_empty(), "movie:2 has no critique at all");
        assert!(
            movies.critique(MOVIE_2).is_empty(),
            "and centering must not manufacture seventeen values for it"
        );
    }

    /// Centering subtracts the per-media mean, so a title above the corpus on an axis reads positive.
    #[test]
    fn critique_is_centered_on_its_own_media_type() {
        use den_index::Facets as _;
        let Some(loaded) = rail_fixture() else { return };
        let movies = seed(&loaded, den_index::MediaType::Movie);
        let raw = movies.critique_raw(MOVIE_1);
        let centered = movies.critique(MOVIE_1);

        assert_eq!(raw.len(), centered.len());
        for ((name, r), (name2, c)) in raw.iter().zip(&centered) {
            assert_eq!(name, name2, "centering preserves order");
            assert!(c <= r, "centering subtracts a non-negative mean: {r} -> {c}");
        }
        assert!(centered.iter().any(|(_, c)| *c > 0.0), "something must be above its own mean");
    }

    /// Both ways a file can fail to be a store, and each must say WHICH — "could not load the dataset"
    /// is the message that cost nineteen minutes of quiet degradation the last time a blob went bad.
    #[test]
    fn refuses_a_file_that_is_not_a_store() {
        let dir = std::env::temp_dir().join("atlas-store-test");
        std::fs::create_dir_all(&dir).unwrap();

        let short = dir.join("short.bin");
        std::fs::write(&short, b"too short to be a header").unwrap();
        let err = MappedStore::open(&short).unwrap_err();
        assert!(err.contains("needs at least"), "should name the length, got: {err}");

        // Long enough to reach the magic check, so it fails on identity rather than on size.
        let wrong = dir.join("wrong-magic.bin");
        std::fs::write(&wrong, vec![0u8; 128]).unwrap();
        let err = MappedStore::open(&wrong).unwrap_err();
        assert!(err.contains("magic"), "should name the magic, got: {err}");
    }
}
