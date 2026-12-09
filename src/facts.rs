//! The dataset's Wikidata facts (`factsSlimFile`, else `factsFile`): when a title came out, its genres, who
//! made it and who is in it, where and in what language — keyed by type and TMDB id, for `/recommend`. The
//! facts are CC0, which is what lets atlas rank on them while holding no TMDB data of its own.
//!
//! Wikidata is open-world: a field left out means unknown, and so does an empty list here. Nothing reading
//! these may treat "not known" as "none".

use den_index::MediaType;
/// The JSON facts reader is test-only — the facts are sections of the store — and it is the only thing
/// here that deserialises or gunzips.
#[cfg(test)]
use serde::Deserialize;
use std::collections::HashMap;
#[cfg(test)]
use std::io::Read;

/// The file layout the JSON reader understands (`"schema"` in the file).
#[cfg(test)]
const SCHEMA: u32 = 1;

/// When a title came out, as its first day (days since 1970-01-01) and how many days the statement covers:
/// one for a day, the whole month or year for a date known only that far. A year-only date is a year, not
/// the first of July.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Released {
    pub first_day: i64,
    pub span_days: i64,
}

impl Released {
    /// `YYYY-MM-DD` at `day`, `month` or `year` precision; the parts past the precision are ignored.
    pub fn parse(date: &str, precision: &str) -> Option<Released> {
        let mut parts = date.splitn(3, '-');
        let year: i64 = parts.next()?.parse().ok()?;
        let month: u32 = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
        let day: u32 = parts.next().and_then(|d| d.get(..2)).and_then(|d| d.parse().ok()).unwrap_or(0);
        match precision {
            "day" if (1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day) => {
                Some(Released { first_day: days_from_civil(year, month, day), span_days: 1 })
            }
            "month" if (1..=12).contains(&month) => Some(Released {
                first_day: days_from_civil(year, month, 1),
                span_days: i64::from(days_in_month(year, month)),
            }),
            "year" => Some(Released {
                first_day: days_from_civil(year, 1, 1),
                span_days: days_from_civil(year + 1, 1, 1) - days_from_civil(year, 1, 1),
            }),
            _ => None,
        }
    }

    /// From the store: days since the epoch, plus the precision code stored beside them.
    ///
    /// The store keeps the DAY and a precision rather than a date string, so the span has to be rebuilt
    /// here — and the span is what "released in 1999" means when a caller asks whether a title falls in a
    /// window. Codes are den-spec `wire/store-v1.md`: 0 day, 1 month, 2 year, 3 decade, 4 century,
    /// 0xFF none. Decade and century widen to their whole span rather than being read as a single year,
    /// which would date a title precisely on the strength of a guess.
    pub fn from_days(days: i32, precision: u8) -> Option<Released> {
        const NONE: i32 = i32::MIN;
        if days == NONE || precision == 0xFF {
            return None;
        }
        let first_day = i64::from(days);
        let year = civil_year(first_day);
        let span = |years: i64| {
            let start = days_from_civil(year, 1, 1);
            Released { first_day: start, span_days: days_from_civil(year + years, 1, 1) - start }
        };
        Some(match precision {
            0 => Released { first_day, span_days: 1 },
            1 => {
                let month = month_of(first_day);
                let start = days_from_civil(year, month, 1);
                Released { first_day: start, span_days: i64::from(days_in_month(year, month)) }
            }
            2 => span(1),
            3 => span(10),
            4 => span(100),
            _ => return None,
        })
    }

    /// A title known only by its year.
    pub fn year(year: i64) -> Released {
        let first_day = days_from_civil(year, 1, 1);
        Released { first_day, span_days: days_from_civil(year + 1, 1, 1) - first_day }
    }

    /// The calendar year it starts in.
    pub fn year_of(&self) -> i64 {
        civil_year(self.first_day)
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn civil_year(days: i64) -> i64 {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    yoe + era * 400 + i64::from(mp >= 10)
}

/// The calendar month a day falls in (Hinnant's `civil_from_days`, month part).
fn month_of(days: i64) -> u32 {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    (if mp < 10 { mp + 3 } else { mp - 9 }) as u32
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// One title's facts, ready to rank on: a view of its row in the columns `Facts` keeps. Entities are Wikidata
/// Q-ids as numbers (`Q42` → 42).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Record<'a> {
    pub imdb_id: Option<&'a str>,
    pub released: Option<Released>,
    /// A series' last air date (P582 end time). Wikidata states it once a series has ended, so an ongoing
    /// series has none — and neither has one nobody dated: absent is unknown, not "still airing".
    pub ended: Option<Released>,
    /// TMDB genre ids through the file's `genreMap`, series' genres named as films' (see `recommend::fold_genre`).
    pub genres: &'a [u16],
    /// Its country of origin (ISO 3166-1).
    pub countries: &'a [[u8; 2]],
    /// ISO 639-1, every original language Wikidata gives.
    pub languages: &'a [[u8; 2]],
    /// Who authored it: directors, creators and screenwriters.
    pub makers: &'a [u32],
    /// Its cast, unordered: Wikidata rarely says who is billed first.
    pub cast: &'a [u32],
    /// Every series of works it belongs to (P179), most specific first. Empty when it is in none.
    pub franchise: &'a [u32],
    /// Where a series first aired (P449): its network or service.
    pub broadcasters: &'a [u32],
    /// What it was adapted from, as kinds rather than ids — the fact "based on a book" needs.
    pub source_kinds: SourceKinds,
    /// Minutes (P2047). 91.4% of films carry one — but a SERIES' value is per EPISODE, not per series, so
    /// "under 90 minutes" means something quite different for each and a caller must not treat them alike.
    pub runtime_minutes: Option<u32>,
}

/// A variable-length column: row `i`'s values are `values[offsets[i]..offsets[i + 1]]`.
struct Lists<T> {
    offsets: Vec<u32>,
    values: Vec<T>,
}

impl<T: Copy> Lists<T> {
    fn new() -> Self {
        Lists { offsets: vec![0], values: Vec::new() }
    }

    fn push(&mut self, row: impl IntoIterator<Item = T>) {
        self.values.extend(row);
        self.offsets.push(self.values.len() as u32);
    }

    fn get(&self, row: usize) -> &[T] {
        &self.values[self.offsets[row] as usize..self.offsets[row + 1] as usize]
    }

    fn shrink(&mut self) {
        self.offsets.shrink_to_fit();
        self.values.shrink_to_fit();
    }
}

/// Every title's facts as columns, one row per title, in ascending (type, TMDB id) order — the store's own
/// row order. They used to be one `HashMap` of per-title structs, eight `Vec`s and a `String` each: most of
/// the heap the index load kept.
struct Columns {
    /// (type, TMDB id) packed as the store packs them: type in the high 32 bits. Ascending.
    keys: Vec<u64>,
    imdb: Lists<u8>,
    released: Vec<Option<Released>>,
    ended: Vec<Option<Released>>,
    genres: Lists<u16>,
    countries: Lists<[u8; 2]>,
    languages: Lists<[u8; 2]>,
    makers: Lists<u32>,
    cast: Lists<u32>,
    franchise: Lists<u32>,
    broadcasters: Lists<u32>,
    source_kinds: Vec<SourceKinds>,
    runtime_minutes: Vec<Option<u32>>,
}

fn pack((media_type, tmdb_id): (MediaType, u32)) -> u64 {
    (u64::from(media_type == MediaType::Tv) << 32) | u64::from(tmdb_id)
}

fn unpack(packed: u64) -> (MediaType, u32) {
    (if packed >> 32 == 1 { MediaType::Tv } else { MediaType::Movie }, packed as u32)
}

impl Columns {
    fn with_capacity(rows: usize) -> Self {
        Columns {
            keys: Vec::with_capacity(rows),
            imdb: Lists::new(),
            released: Vec::with_capacity(rows),
            ended: Vec::with_capacity(rows),
            genres: Lists::new(),
            countries: Lists::new(),
            languages: Lists::new(),
            makers: Lists::new(),
            cast: Lists::new(),
            franchise: Lists::new(),
            broadcasters: Lists::new(),
            source_kinds: Vec::with_capacity(rows),
            runtime_minutes: Vec::with_capacity(rows),
        }
    }

    /// Append a row; rows must arrive in ascending key order.
    fn push(&mut self, key: (MediaType, u32), record: Record<'_>) {
        debug_assert!(self.keys.last().is_none_or(|&last| last < pack(key)));
        self.keys.push(pack(key));
        self.imdb.push(record.imdb_id.unwrap_or_default().bytes());
        self.released.push(record.released);
        self.ended.push(record.ended);
        self.genres.push(record.genres.iter().copied());
        self.countries.push(record.countries.iter().copied());
        self.languages.push(record.languages.iter().copied());
        self.makers.push(record.makers.iter().copied());
        self.cast.push(record.cast.iter().copied());
        self.franchise.push(record.franchise.iter().copied());
        self.broadcasters.push(record.broadcasters.iter().copied());
        self.source_kinds.push(record.source_kinds);
        self.runtime_minutes.push(record.runtime_minutes);
    }

    fn shrink(&mut self) {
        for lists in [&mut self.makers, &mut self.cast, &mut self.franchise, &mut self.broadcasters] {
            lists.shrink();
        }
        self.imdb.shrink();
        self.genres.shrink();
        self.countries.shrink();
        self.languages.shrink();
    }

    fn row(&self, row: usize) -> Record<'_> {
        let imdb = self.imdb.get(row);
        Record {
            // Written from a `&str`, so always UTF-8; empty is none.
            imdb_id: (!imdb.is_empty()).then(|| std::str::from_utf8(imdb).unwrap_or_default()),
            released: self.released[row],
            ended: self.ended[row],
            genres: self.genres.get(row),
            countries: self.countries.get(row),
            languages: self.languages.get(row),
            makers: self.makers.get(row),
            cast: self.cast.get(row),
            franchise: self.franchise.get(row),
            broadcasters: self.broadcasters.get(row),
            source_kinds: self.source_kinds[row],
            runtime_minutes: self.runtime_minutes[row],
        }
    }
}

/// What a title was adapted from, folded to a closed vocabulary by the dataset (`basedOnKind`).
///
/// A bitmask, because a title is often several at once and honestly so: Coriolanus is adapted from a book and
/// a play, The Day the Earth Stood Still from a book and an earlier film.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceKinds(u16);

impl SourceKinds {
    pub const BOOK: u16 = 1 << 0;
    pub const COMIC: u16 = 1 << 1;
    pub const PLAY: u16 = 1 << 2;
    pub const GAME: u16 = 1 << 3;
    pub const SCREEN: u16 = 1 << 4;
    pub const MUSIC: u16 = 1 << 5;
    pub const FRANCHISE: u16 = 1 << 6;
    pub const CHARACTER: u16 = 1 << 7;
    pub const OTHER: u16 = 1 << 8;

    /// The dataset's vocabulary. An unknown name is IGNORED rather than folded into `OTHER`: a new name here
    /// means the producer grew a kind, and quietly absorbing it would hide that from whoever reads the counts.
    pub fn parse(name: &str) -> Option<u16> {
        Some(match name {
            "book" => Self::BOOK,
            "comic" => Self::COMIC,
            "play" => Self::PLAY,
            "game" => Self::GAME,
            "screen" => Self::SCREEN,
            "music" => Self::MUSIC,
            "franchise" => Self::FRANCHISE,
            "character" => Self::CHARACTER,
            "other" => Self::OTHER,
            _ => return None,
        })
    }

    pub fn contains(self, kind: u16) -> bool {
        self.0 & kind != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The mask itself, for callers testing several kinds at once.
    pub fn raw(self) -> u16 {
        self.0
    }

    /// The kinds a mask holds, named — so a parsed query can say what it understood rather than a number.
    pub fn names(mask: u16) -> Vec<&'static str> {
        [
            (Self::BOOK, "book"),
            (Self::COMIC, "comic"),
            (Self::PLAY, "play"),
            (Self::GAME, "game"),
            (Self::SCREEN, "screen"),
            (Self::MUSIC, "music"),
            (Self::FRANCHISE, "franchise"),
            (Self::CHARACTER, "character"),
            (Self::OTHER, "other"),
        ]
        .into_iter()
        .filter(|&(bit, _)| mask & bit != 0)
        .map(|(_, name)| name)
        .collect()
    }
}

impl Facts {
    /// Every series a given broadcaster first aired (P449), by the broadcaster's Q-id.
    ///
    /// 92.1% of series carry one and nothing could ask: `q=hbo` answered by trigram with *Oh Boy!* and
    /// *A Coffee in Berlin*. Films carry none at all, so this is a series-only fact and a caller asking for
    /// one is asking for series.
    pub fn titles_on_broadcaster(&self, qid: u32) -> Vec<(MediaType, u32)> {
        self.rows_where(|record| record.broadcasters.contains(&qid))
    }

    /// The keys of the rows `keep` admits, in row order.
    fn rows_where(&self, keep: impl Fn(&Record<'_>) -> bool) -> Vec<(MediaType, u32)> {
        (0..self.len()).filter(|&row| keep(&self.columns.row(row))).map(|row| self.key(row)).collect()
    }

    fn key(&self, row: usize) -> (MediaType, u32) {
        unpack(self.columns.keys[row])
    }

    /// Every title adapted from any of the kinds in `mask`, and every title carrying `genre`.
    ///
    /// These exist because a facet that cannot PROPOSE candidates cannot rank them. Country and decade have
    /// had a lane since the beginning; source kind and genre had none, so a query naming only one of them
    /// was answered entirely by the plot vectors' 200 nearest — `total` pinned to exactly LANE — and the
    /// 4,750 titles that actually are book adaptations were never in the running at all.
    ///
    /// A linear scan of ~38k records, unsorted: the caller orders by votes, which live in facets.bin rather
    /// than here. Measured at well under a millisecond, and it keeps this type free of a second index to
    /// hold consistent.
    pub fn titles_with_source_kind(&self, mask: u16) -> Vec<(MediaType, u32)> {
        self.rows_where(|record| record.source_kinds.raw() & mask != 0)
    }

    pub fn titles_with_genre(&self, genre: u16) -> Vec<(MediaType, u32)> {
        self.rows_where(|record| record.genres.contains(&genre))
    }
}

/// Someone the facts credit as a director, creator or cast member.
#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub name: Box<str>,
    /// Their TMDB person id (P4985), when Wikidata has it.
    pub tmdb_id: Option<u32>,
}

/// The names each title goes by besides the one it is displayed under: its English title, original title and
/// aliases.
pub type Titles = HashMap<(MediaType, u32), Vec<Box<str>>>;

pub struct Facts {
    columns: Columns,
    /// The credited people, sorted by Q-id.
    people: Vec<(u32, Person)>,
    /// Each name and alias, as a hash of its `name_key`, and who goes by it: sorted by hash, then most credited
    /// first. A hash rather than the name keeps ~170k strings out of memory; two of them sharing a 64-bit hash is
    /// a one-in-a-billion chance.
    named: Vec<(u64, u32)>,
    /// Every title's other names, until the display title index takes them (`take_titles`).
    titles: Titles,
}

/// How a name is looked up: folded, and its words joined by single spaces, so "Bong Joon-ho" is "bong joon ho".
/// Folding decomposes and drops combining marks the same way for the name and the query, so a name in any script
/// still meets itself.
pub fn name_key(name: &str) -> String {
    den_titlesearch::fold(name)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Facts {
    pub fn get(&self, tmdb_id: u32, media_type: MediaType) -> Option<Record<'_>> {
        let row = self.columns.keys.binary_search(&pack((media_type, tmdb_id))).ok()?;
        Some(self.columns.row(row))
    }

    /// The TMDB id of the title of `media_type` whose IMDb id is `imdb`. A scan of the one column: a Stremio meta
    /// request asks it once, and keeping a second index in step with the columns would cost more than it saves.
    pub fn tmdb_of_imdb(&self, media_type: MediaType, imdb: &str) -> Option<u32> {
        (0..self.len()).find_map(|row| {
            let (kind, id) = self.key(row);
            (kind == media_type && self.columns.imdb.get(row) == imdb.as_bytes()).then_some(id)
        })
    }

    /// A credited person, by Q-id.
    pub fn person(&self, qid: u32) -> Option<&Person> {
        self.people.binary_search_by_key(&qid, |(q, _)| *q).ok().map(|i| &self.people[i].1)
    }

    /// The people going by a name (`name_key`), most credited first.
    pub fn people_named(&self, key: &str) -> Vec<u32> {
        let hash = fnv1a(key);
        let start = self.named.partition_point(|&(h, _)| h < hash);
        self.named[start..].iter().take_while(|&&(h, _)| h == hash).map(|&(_, qid)| qid).collect()
    }

    /// Every title's other names, handed over once: the display title index keeps them, so the facts don't.
    pub fn take_titles(&mut self) -> Titles {
        std::mem::take(&mut self.titles)
    }

    pub fn len(&self) -> usize {
        self.columns.keys.len()
    }

    /// Every title the facts describe, ascending by (type, TMDB id): films, then series.
    pub fn keys(&self) -> impl Iterator<Item = (MediaType, u32)> + '_ {
        self.columns.keys.iter().map(|&packed| unpack(packed))
    }

    /// Read a facts file, plain or gzipped. Parsed from memory rather than streamed: a stream parsed about three
    /// times slower, and the index load waits on it, while the file's ~24 MB are held only until it is parsed.
    /// The facts, out of the store.
    ///
    /// Same shape, same API, different input — so `/recommend`, people search, the rail's authorship and
    /// the display index all keep working untouched while `factsFile` stops being published. That blob is
    /// 43 MB of the release and 1.04 s of a 1.6 s load, and it is read by atlas alone: nothing serves it
    /// and no client fetches it.
    ///
    /// Kept as columns in the store's row order, the entity indices resolved to Q-ids, the genres folded and
    /// the codes cased once here rather than per read.
    pub fn from_store(store: &den_store::Store<'_>) -> Result<Facts, String> {
        let err = |e: den_store::StoreError| e.to_string();
        let keys = store.per_row::<u64>("keys").map_err(err)?;
        let strings = store.strings().map_err(err)?;
        let imdb = store.per_row::<u32>("imdb").map_err(err)?;
        let released = store.per_row::<i32>("released").map_err(err)?;
        let released_prec = store.per_row::<u8>("released_prec").map_err(err)?;
        let runtime = store.per_row::<u16>("runtime").map_err(err)?;
        // Optional: a store written before series carried an end date has neither section.
        let ended = store.per_row::<i32>("ended").ok().zip(store.per_row::<u8>("ended_prec").ok());
        // A list in store-v2, one value in store-v1: `franchises` reads either as a list.
        let franchises = store.franchises().map_err(err)?;
        // u32 in the store, u16 here: a TMDB genre id fits in 16 bits and `Record` has always held them
        // that way. The width check in den-store caught this being read as u16 directly — the section is
        // aligned and whole either way, so it would have returned twice as many wrong numbers.
        let genres = store.list::<u32>("genres_v", "genres_o").map_err(err)?;
        let countries = store.list::<u32>("countries_v", "countries_o").map_err(err)?;
        let languages = store.list::<u32>("languages_v", "languages_o").map_err(err)?;
        let makers = store.list::<u32>("makers_v", "makers_o").map_err(err)?;
        let cast = store.list::<u32>("cast_v", "cast_o").map_err(err)?;
        let broadcasters = store.list::<u32>("broadcasters_v", "broadcasters_o").map_err(err)?;
        let based_kind = store.list::<u32>("based_kind_v", "based_kind_o").map_err(err)?;
        let alias_titles = store.list::<u32>("alias_titles_v", "alias_titles_o").map_err(err)?;
        let ent_qid = store.column::<u32>("ent_qid").map_err(err)?;
        let ent_name = store.column::<u32>("ent_name").map_err(err)?;
        let ent_tmdb = store.column::<u32>("ent_tmdb").map_err(err)?;
        let ent_alias = store.list_of::<u32>("ent_alias_v", "ent_alias_o", ent_qid.len()).map_err(err)?;

        // A two-letter code out of the dictionary; anything else is not one and is skipped rather than
        // truncated into a plausible wrong country. `fold` applies the case the JSON reader applied —
        // countries upper, languages lower — because callers compare these to literals.
        //
        // The two extra rules are the JSON reader's `codes()`, and they are here so the two agree on
        // inputs the current corpus happens not to contain: a code must be ALPHABETIC (`"1A"` is not a
        // country), and a list is DEDUPLICATED after casing (`["us", "US"]` is one country, not two, and
        // a duplicate would double that country's weight wherever a caller counts them).
        let codes_of = |ids: &[u32], fold: fn(&u8) -> u8| -> Vec<[u8; 2]> {
            let mut out: Vec<[u8; 2]> = Vec::new();
            for &id in ids {
                let Some(text) = strings.get(id) else { continue };
                let [a, b] = text.as_bytes() else { continue };
                let code = [fold(a), fold(b)];
                if code.iter().all(u8::is_ascii_alphabetic) && !out.contains(&code) {
                    out.push(code);
                }
            }
            out
        };

        // Entity lists hold INDICES into the entity table, not Q-ids — the store interns them so a
        // 7-digit Q-id costs the same as a 5-digit one. Every consumer here expects Q-ids, so they are
        // resolved on the way out. Reading the index as a Q-id is silent and catastrophic: it is a valid
        // small number that names a different person.
        let qid_of = |i: u32| -> Option<u32> { ent_qid.get(i as usize).copied() };
        let qids = |ids: &[u32]| -> Vec<u32> { ids.iter().filter_map(|&i| qid_of(i)).collect() };

        let mut columns = Columns::with_capacity(keys.len());
        let mut titles: Titles = HashMap::new();
        let mut credited: HashMap<u32, u32> = HashMap::new();
        for (i, &packed) in keys.iter().enumerate() {
            let row = den_store::Row(i);
            let media_type = if (packed >> 32) == 1 { MediaType::Tv } else { MediaType::Movie };
            let key = (media_type, packed as u32);

            let makers_row: Vec<u32> = qids(makers.get(row));
            let cast_row: Vec<u32> = qids(cast.get(row));
            for &qid in makers_row.iter().chain(cast_row.iter().filter(|q| !makers_row.contains(q))) {
                *credited.entry(qid).or_default() += 1;
            }

            let names: Vec<Box<str>> = alias_titles
                .get(row)
                .iter()
                .filter_map(|&id| strings.get(id))
                .filter(|name| !name.trim().is_empty())
                .map(|name| name.to_owned().into_boxed_str())
                .collect();
            if !names.is_empty() {
                titles.insert(key, names);
            }

            // Folded HERE, not in the writer: `fold_genre` expands TMDB's series composites
            // (10765 "Sci-Fi & Fantasy" → Sci-Fi and Fantasy) and lives in one language.
            let mut genres_row: Vec<u16> = Vec::new();
            for id in genres.get(row).iter().filter_map(|&g| u16::try_from(g).ok()) {
                for &genre in crate::recommend::fold_genre(id) {
                    if !genres_row.contains(&genre) {
                        genres_row.push(genre);
                    }
                }
            }
            let countries_row = codes_of(countries.get(row), u8::to_ascii_uppercase);
            let languages_row = codes_of(languages.get(row), u8::to_ascii_lowercase);
            let broadcasters_row = qids(broadcasters.get(row));
            columns.push(
                key,
                Record {
                    imdb_id: strings.get(imdb[i]).filter(|id| id.starts_with("tt")),
                    released: Released::from_days(released[i], released_prec[i]),
                    ended: ended.and_then(|(days, prec)| Released::from_days(days[i], prec[i])),
                    genres: &genres_row,
                    countries: &countries_row,
                    languages: &languages_row,
                    makers: &makers_row,
                    cast: &cast_row,
                    // Raw Q-ids, not entity indices: the entity table holds almost no franchises.
                    franchise: franchises.get(row),
                    broadcasters: &broadcasters_row,
                    source_kinds: SourceKinds(
                        based_kind
                            .get(row)
                            .iter()
                            .filter_map(|&id| strings.get(id))
                            .filter_map(SourceKinds::parse)
                            .fold(0, |mask, kind| mask | kind),
                    ),
                    runtime_minutes: (runtime[i] > 0).then(|| u32::from(runtime[i])),
                },
            );
        }

        // Only the people a record credits: the entity table also names genres, franchises and places.
        let mut people: Vec<(u32, Person)> = Vec::new();
        let mut named: Vec<(u64, u32)> = Vec::new();
        for (at, &qid) in ent_qid.iter().enumerate() {
            if !credited.contains_key(&qid) {
                continue;
            }
            let Some(name) = strings.get(ent_name[at]) else { continue };
            let tmdb = (ent_tmdb[at] != den_store::NONE_U32).then_some(ent_tmdb[at]);
            people.push((qid, Person { name: name.to_owned().into_boxed_str(), tmdb_id: tmdb }));
            // The name AND every alias: 64,075 entities have them, and without them a search for
            // "Michael James Vogel" finds nothing while "Mike Vogel" works.
            for alias in std::iter::once(name)
                .chain(ent_alias.get(den_store::Row(at)).iter().filter_map(|&id| strings.get(id)))
            {
                // Two characters, as the JSON reader required. A one-character key is not a name anyone
                // searches; the two readers are held to answering identically, and this was the one place
                // they did not — an entity folding to "X" was findable from the store and not from the
                // file, which the comparison test's four hard-coded names could never show.
                let key = name_key(alias);
                if key.chars().count() >= 2 {
                    named.push((fnv1a(&key), qid));
                }
            }
        }
        people.sort_unstable_by_key(|(qid, _)| *qid);
        people.dedup_by_key(|(qid, _)| *qid);
        people.shrink_to_fit();
        named.sort_unstable_by_key(|&(hash, qid)| (hash, std::cmp::Reverse(credited[&qid]), qid));
        named.dedup();
        named.shrink_to_fit();
        columns.shrink();
        Ok(Facts { columns, people, named, titles })
    }

    /// The `factsSlimFile`/`factsFile` sidecar.
    ///
    /// **Tests only.** The facts are sections of the store and the sidecar is not published; `Facts::read`,
    /// which took a path and picked between four candidate files, is gone with it. This reader stays
    /// behind `#[cfg(test)]` so the parity test below still has something to hold `from_store` to — and so
    /// the unit tests of Wikidata's open-world shapes (an `imdbId` that is a list, a `titles` object, a
    /// year-precision date) keep a small file to state them on.
    #[cfg(test)]
    pub fn from_bytes(raw: &[u8]) -> Result<Facts, String> {
        if !raw.starts_with(&[0x1f, 0x8b]) {
            return Facts::from_json(raw);
        }
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(raw).read_to_end(&mut plain).map_err(|e| format!("gunzip: {e}"))?;
        Facts::from_json(&plain)
    }

    #[cfg(test)]
    fn from_json(json: &[u8]) -> Result<Facts, String> {
        let file: RawFile = serde_json::from_slice(json).map_err(|e| format!("parse: {e}"))?;
        if file.schema != SCHEMA {
            return Err(format!("schema {} (this atlas reads {SCHEMA})", file.schema));
        }
        let genre_map: HashMap<u32, u16> = file
            .genre_map
            .iter()
            .filter_map(|(q, genre)| Some((qid(q)?, genre.movie.or(genre.tv)?)))
            .collect();
        let mut records: std::collections::BTreeMap<u64, OwnedRecord> = std::collections::BTreeMap::new();
        let mut titles: Titles = HashMap::new();
        for raw in file.records {
            let media_type = match raw.media_type.as_str() {
                "movie" => MediaType::Movie,
                "tv" => MediaType::Tv,
                _ => continue,
            };
            let entities = |ids: Option<Vec<String>>| -> Vec<u32> {
                let mut out: Vec<u32> = Vec::new();
                for id in ids.unwrap_or_default().iter().filter_map(|q| qid(q)) {
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
                out
            };
            let mut genres: Vec<u16> = Vec::new();
            for q in entities(raw.genres) {
                for &genre in genre_map.get(&q).map_or(&[][..], |&g| crate::recommend::fold_genre(g)) {
                    if !genres.contains(&genre) {
                        genres.push(genre);
                    }
                }
            }
            // Directors, creators AND screenwriters. Screenwriters were harvested all along and dropped
            // here, on a reading of "maker" that Wikidata does not share: P58 is 70% of records, and it
            // is the only credit linking David Simon to We Own This City and The Plot Against America —
            // 2 of his 8 titles, unreachable from the rail's heaviest term. `rail_ab.rs` built its maker
            // set from the raw JSON including screenwriters, so W_MAKER was tuned against this union and
            // serving used a smaller one.
            let mut makers = entities(raw.directors);
            for id in entities(raw.creators).into_iter().chain(entities(raw.screenwriters)) {
                if !makers.contains(&id) {
                    makers.push(id);
                }
            }
            if let Some(t) = raw.titles {
                let mut names: Vec<Box<str>> = Vec::new();
                for title in t.en.into_iter().chain(t.orig).chain(t.aliases.unwrap_or_default()) {
                    if !title.trim().is_empty() && !names.iter().any(|n| **n == *title) {
                        names.push(title.into_boxed_str());
                    }
                }
                if !names.is_empty() {
                    titles.entry((media_type, raw.tmdb_id)).or_insert(names);
                }
            }
            let record = OwnedRecord {
                imdb_id: raw.imdb_id.and_then(OneOrMany::first).filter(|id| id.starts_with("tt")),
                // A film is released; a series starts.
                released: raw.released.or(raw.started).and_then(|r| Released::parse(&r.date, &r.precision)),
                ended: raw.ended.and_then(|r| Released::parse(&r.date, &r.precision)),
                genres,
                // `countries` alone. This used to prefer a `productionCountries` field that the harvester
                // has never shipped — 0 of 47,618 records — so the preferred branch was unreachable and a
                // test asserted that it won.
                countries: codes(raw.countries, u8::to_ascii_uppercase),
                languages: codes(raw.languages, u8::to_ascii_lowercase),
                makers,
                cast: entities(raw.cast),
                franchise: entities(raw.franchise.map(OneOrMany::all)),
                broadcasters: entities(raw.broadcaster),
                runtime_minutes: raw.runtime_minutes,
                source_kinds: SourceKinds(
                    raw.based_on_kind
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|name| SourceKinds::parse(name))
                        .fold(0, |mask, kind| mask | kind),
                ),
            };
            // The first record wins a duplicate, as in the labels index.
            records.entry(pack((media_type, raw.tmdb_id))).or_insert(record);
        }
        // Only the people a record credits are kept; the entities also name genres and franchises.
        let mut credited: HashMap<u32, u32> = HashMap::new();
        for record in records.values() {
            for &qid in record.makers.iter().chain(record.cast.iter().filter(|q| !record.makers.contains(q)))
            {
                *credited.entry(qid).or_default() += 1;
            }
        }
        let RawEntities { mut people, mut named } = file.entities;
        people.retain(|(qid, _)| credited.contains_key(qid));
        people.sort_unstable_by_key(|(qid, _)| *qid);
        people.dedup_by_key(|(qid, _)| *qid);
        people.shrink_to_fit();
        named.retain(|(_, qid)| credited.contains_key(qid));
        named.sort_unstable_by_key(|&(hash, qid)| (hash, std::cmp::Reverse(credited[&qid]), qid));
        named.dedup();
        named.shrink_to_fit();
        let mut columns = Columns::with_capacity(records.len());
        for (&packed, record) in &records {
            columns.push(unpack(packed), record.view());
        }
        Ok(Facts { columns, people, named, titles })
    }
}

/// A title's facts as the JSON reader builds them, before they join the columns in key order.
#[cfg(test)]
struct OwnedRecord {
    imdb_id: Option<String>,
    released: Option<Released>,
    ended: Option<Released>,
    genres: Vec<u16>,
    countries: Vec<[u8; 2]>,
    languages: Vec<[u8; 2]>,
    makers: Vec<u32>,
    cast: Vec<u32>,
    franchise: Vec<u32>,
    broadcasters: Vec<u32>,
    source_kinds: SourceKinds,
    runtime_minutes: Option<u32>,
}

#[cfg(test)]
impl OwnedRecord {
    fn view(&self) -> Record<'_> {
        Record {
            imdb_id: self.imdb_id.as_deref(),
            released: self.released,
            ended: self.ended,
            genres: &self.genres,
            countries: &self.countries,
            languages: &self.languages,
            makers: &self.makers,
            cast: &self.cast,
            franchise: &self.franchise,
            broadcasters: &self.broadcasters,
            source_kinds: self.source_kinds,
            runtime_minutes: self.runtime_minutes,
        }
    }
}

/// FNV-1a, 64-bit: the hash names are kept by.
fn fnv1a(text: &str) -> u64 {
    text.bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

/// `Q42` → 42. The store interns entities, so only the JSON reader parses a Q-id.
#[cfg(test)]
fn qid(id: &str) -> Option<u32> {
    id.strip_prefix('Q')?.parse().ok()
}

/// Two-letter codes, cased by `case`; anything else dropped.
#[cfg(test)]
fn codes(values: Option<Vec<String>>, case: fn(&u8) -> u8) -> Vec<[u8; 2]> {
    let mut out: Vec<[u8; 2]> = Vec::new();
    for value in values.unwrap_or_default() {
        if let [a, b] = value.as_bytes() {
            let code = [case(a), case(b)];
            if code.iter().all(u8::is_ascii_alphabetic) && !out.contains(&code) {
                out.push(code);
            }
        }
    }
    out
}

#[cfg(test)]
#[derive(Deserialize)]
struct RawFile {
    schema: u32,
    #[serde(default, rename = "genreMap")]
    genre_map: HashMap<String, RawGenre>,
    #[serde(default)]
    records: Vec<RawRecord>,
    /// Q-id → the names of what the records refer to.
    #[serde(default)]
    entities: RawEntities,
}

/// The file's `entities`, read straight into what atlas keeps of them — each one's name and TMDB person id, and a
/// hash of every name and alias — so a map of 100k-odd string keys never exists.
#[cfg(test)]
#[derive(Default)]
struct RawEntities {
    people: Vec<(u32, Person)>,
    named: Vec<(u64, u32)>,
}

#[cfg(test)]
impl<'de> Deserialize<'de> for RawEntities {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entities;
        impl<'de> serde::de::Visitor<'de> for Entities {
            type Value = RawEntities;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map of Q-ids to entities")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<RawEntities, A::Error> {
                let mut out = RawEntities::default();
                while let Some((key, entity)) = map.next_entry::<String, RawEntity>()? {
                    let (Some(qid), Some(name)) = (qid(&key), entity.en) else { continue };
                    for alias in std::iter::once(name.as_str())
                        .chain(entity.aliases.iter().flatten().map(String::as_str))
                    {
                        let key = name_key(alias);
                        if key.chars().count() >= 2 {
                            out.named.push((fnv1a(&key), qid));
                        }
                    }
                    let tmdb_id = entity.tmdb_person_id.and_then(|id| id.parse().ok());
                    out.people.push((qid, Person { name: name.into_boxed_str(), tmdb_id }));
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(Entities)
    }
}

#[cfg(test)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntity {
    en: Option<String>,
    tmdb_person_id: Option<String>,
    aliases: Option<Vec<String>>,
}

#[cfg(test)]
#[derive(Deserialize)]
struct RawTitles {
    en: Option<String>,
    orig: Option<String>,
    aliases: Option<Vec<String>>,
}

#[cfg(test)]
#[derive(Deserialize)]
struct RawGenre {
    movie: Option<u16>,
    tv: Option<u16>,
}

#[cfg(test)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRecord {
    media_type: String,
    tmdb_id: u32,
    imdb_id: Option<OneOrMany>,
    released: Option<RawReleased>,
    started: Option<RawReleased>,
    ended: Option<RawReleased>,
    genres: Option<Vec<String>>,
    countries: Option<Vec<String>>,
    languages: Option<Vec<String>>,
    directors: Option<Vec<String>>,
    creators: Option<Vec<String>>,
    screenwriters: Option<Vec<String>>,
    cast: Option<Vec<String>>,
    franchise: Option<OneOrMany>,
    broadcaster: Option<Vec<String>>,
    titles: Option<RawTitles>,
    based_on_kind: Option<Vec<String>>,
    runtime_minutes: Option<u32>,
}

/// A statement Wikidata may make once or several times — an IMDb id, a franchise — written as a string or a
/// list of them. An IMDb id reads the first; a franchise reads them all.
#[cfg(test)]
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[cfg(test)]
impl OneOrMany {
    fn first(self) -> Option<String> {
        match self {
            OneOrMany::One(value) => Some(value),
            OneOrMany::Many(values) => values.into_iter().next(),
        }
    }

    fn all(self) -> Vec<String> {
        match self {
            OneOrMany::One(value) => vec![value],
            OneOrMany::Many(values) => values,
        }
    }
}

#[cfg(test)]
#[derive(Deserialize)]
struct RawReleased {
    date: String,
    precision: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A small facts file in the published layout. The ids are made up for the test.
    pub(crate) const SAMPLE: &str = r#"{
      "schema": 1,
      "datasetVersion": "v1",
      "entities": {"Q1": {"en": "A Director", "tmdbPersonId": "11"}, "Q2": {"en": "Lead Actor", "aliases": ["Bong Joon-ho", "기생충 배우"]},
                   "Q7": {"en": "Lead Actor"}, "Q50": {"en": "A Franchise"}},
      "genreMap": {"Q100": {"movie": 80, "tv": 80}, "Q101": {"movie": 18, "tv": 18}, "Q102": {"tv": 10765}},
      "records": [
        {"mediaType": "movie", "tmdbId": 1, "imdbId": ["tt0000001", "tt9999999"],
         "titles": {"en": "One", "orig": "하나", "aliases": ["Uno", "One"]},
         "released": {"date": "2026-09-01", "precision": "day"},
         "genres": ["Q100", "Q101", "Q999"], "directors": ["Q1"], "screenwriters": ["Q1", "Q9"],
         "cast": ["Q2", "Q3", "Q2"],
         "countries": ["us", "DK"], "languages": ["SV"], "franchise": ["Q50", "Q51"],
         "basedOn": ["Q60", "Q61"], "basedOnKind": ["book", "play"]},
        {"mediaType": "tv", "tmdbId": 1, "started": {"date": "2010-00-00", "precision": "year"},
         "genres": ["Q102"], "creators": ["Q7"], "countries": ["KR"], "broadcaster": ["Q80"], "hasVector": false},
        {"mediaType": "movie", "tmdbId": 2}
      ]
    }"#;

    /// The store path against the JSON path, on the REAL artifacts. Opt-in via `DEN_STORE` + `DEN_FACTS`.
    ///
    /// This is the test that matters for the migration: `Facts::from_store` has to answer the same
    /// questions `Facts::read` did, for every title and every person, or `/recommend`, people search and
    /// the rail's authorship all change without anything failing. The route tests above run on the JSON
    /// fixture and cannot see a difference between the two readers.
    #[test]
    fn the_store_answers_what_the_json_did() {
        let (Ok(store_path), Ok(facts_path)) = (std::env::var("DEN_STORE"), std::env::var("DEN_FACTS"))
        else {
            eprintln!("SKIP: set DEN_STORE and DEN_FACTS to compare the two readers");
            return;
        };
        let mapped = crate::store::MappedStore::open(std::path::Path::new(&store_path)).expect("store");
        let mut from_store = Facts::from_store(&mapped.view()).expect("facts from the store");
        let raw = std::fs::read(&facts_path).expect("read the facts sidecar");
        let mut from_json = Facts::from_bytes(&raw).expect("facts from json");

        assert_eq!(from_store.len(), from_json.len(), "record count");

        let mut differ = Vec::new();
        for (media, id) in from_json.keys() {
            let want = from_json.get(id, media).expect("json record");
            let Some(got) = from_store.get(id, media) else {
                differ.push(format!("{media:?}:{id} missing from the store"));
                continue;
            };
            if got != want {
                // Name the FIELD that differs, not two 400-character Debug dumps to eyeball.
                let mut fields = Vec::new();
                if got.imdb_id != want.imdb_id {
                    fields.push("imdb_id");
                }
                if got.released != want.released {
                    fields.push("released");
                }
                if got.ended != want.ended {
                    fields.push("ended");
                }
                if got.genres != want.genres {
                    fields.push("genres");
                }
                if got.countries != want.countries {
                    fields.push("countries");
                }
                if got.languages != want.languages {
                    fields.push("languages");
                }
                if got.makers != want.makers {
                    fields.push("makers");
                }
                if got.cast != want.cast {
                    fields.push("cast");
                }
                if got.franchise != want.franchise {
                    fields.push("franchise");
                }
                if got.broadcasters != want.broadcasters {
                    fields.push("broadcasters");
                }
                if got.source_kinds != want.source_kinds {
                    fields.push("source_kinds");
                }
                if got.runtime_minutes != want.runtime_minutes {
                    fields.push("runtime_minutes");
                }
                differ.push(format!("{media:?}:{id} differs in {}", fields.join(", ")));
            }
        }
        eprintln!("records differing: {} of {}", differ.len(), from_json.len());
        for line in &differ {
            eprintln!("  {line}");
        }
        // With DEN_GENRE_REPORT set, dump the genre disagreements with their titles so the two routes
        // can be judged on real shows rather than on the schema.
        if std::env::var("DEN_GENRE_REPORT").is_ok() {
            for (media, id) in from_json.keys() {
                let (Some(a), Some(b)) = (from_json.get(id, media), from_store.get(id, media)) else {
                    continue;
                };
                if a.genres != b.genres {
                    println!("GENRE\t{media:?}\t{id}\t{:?}\t{:?}", a.genres, b.genres);
                }
            }
        }
        assert!(
            differ.is_empty(),
            "{} of {} records differ; first few:\n{}",
            differ.len(),
            from_json.len(),
            differ.iter().take(3).cloned().collect::<Vec<_>>().join("\n")
        );

        // People search: the same names must find the same people.
        for name in ["bong joon ho", "david simon", "mike vogel", "michael james vogel"] {
            let a = from_store.people_named(name);
            let b = from_json.people_named(name);
            assert_eq!(a, b, "people_named({name:?})");
        }

        // A TITLE'S OTHER NAMES. Compared separately because they are not on a `Record` — they live in
        // their own map, handed to the display title index by `take_titles`. That is exactly why the record
        // comparison above passed for all 47,618 records while the writer stored only `titles.aliases` and
        // dropped `titles.en` and `titles.orig`: 14,534 titles had a name findable neither as an alias nor
        // as their card title, which is most of the original-language corpus.
        let store_titles = from_store.take_titles();
        let json_titles = from_json.take_titles();
        let mut name_diff = Vec::new();
        for (key, want) in &json_titles {
            match store_titles.get(key) {
                Some(got) if got == want => {}
                Some(got) => name_diff.push(format!("{key:?}: store {got:?} vs json {want:?}")),
                None => name_diff.push(format!("{key:?}: no names in the store; json has {want:?}")),
            }
        }
        for key in store_titles.keys() {
            if !json_titles.contains_key(key) {
                name_diff.push(format!("{key:?}: names in the store the json does not have"));
            }
        }
        assert!(
            name_diff.is_empty(),
            "{} of {} titles have different names; first few:\n{}",
            name_diff.len(),
            json_titles.len(),
            name_diff.iter().take(5).cloned().collect::<Vec<_>>().join("\n")
        );
    }

    /// `basedOn` was parsed away entirely, so "films based on a book" could not be answered from a file that
    /// carried the answer. The kinds come pre-folded by the producer; the Q-ids are NOT read — "adaptations
    /// of the same source" is a relation nothing asks for, and a parsed-but-unread field is how the next
    /// reader concludes it is load-bearing.
    #[test]
    fn reads_what_a_title_was_adapted_from() {
        let facts = Facts::from_bytes(SAMPLE.as_bytes()).unwrap();
        let film = facts.get(1, MediaType::Movie).unwrap();
        assert!(film.source_kinds.contains(SourceKinds::BOOK));
        assert!(film.source_kinds.contains(SourceKinds::PLAY), "a title can be adapted from several kinds");
        assert!(!film.source_kinds.contains(SourceKinds::SCREEN));

        // Absent means UNKNOWN, not "an original work" — nothing may rank a missing statement as a negative.
        let series = facts.get(1, MediaType::Tv).unwrap();
        assert!(series.source_kinds.is_empty());
    }

    /// store-v2, as the real writer wrote den-spec's fixture: movie:1 is in two series, Q114 then Q105, and
    /// both reach the record in that order. store-v1 kept the first alone, and some titles meet their siblings
    /// only through the second (oxyc/den-atlas#43).
    #[test]
    fn the_store_gives_every_series_in_order() {
        let Some(path) = crate::store::spec_fixture() else { return };
        let mapped = crate::store::MappedStore::open(&path).expect("the fixture maps");
        let facts = Facts::from_store(&mapped.view()).expect("facts from the store");
        assert_eq!(facts.get(1, MediaType::Movie).unwrap().franchise, vec![114, 105]);
        assert!(facts.get(2, MediaType::Movie).unwrap().franchise.is_empty());
        assert!(facts.get(10, MediaType::Tv).unwrap().franchise.is_empty());
    }

    /// A store published before store-v2 still loads, whole — `LoadedStore::open` runs every check serving
    /// does — and its single series reads as a list of one. That is what lets this ship before the dataset
    /// that writes v2, and keeps it serving if the dataset is rolled back.
    #[test]
    fn a_store_v1_file_still_loads_with_its_series_as_a_list_of_one() {
        let Some(path) = crate::store::spec_vectors("store-v1.store") else { return };
        let loaded = crate::store::LoadedStore::open(&path).expect("a store-v1 file still loads");
        assert_eq!(loaded.view().format_version(), 1);
        let facts = Facts::from_store(&loaded.view()).expect("facts from a v1 store");
        assert_eq!(facts.get(1, MediaType::Movie).unwrap().franchise, vec![105]);
        assert!(facts.get(2, MediaType::Movie).unwrap().franchise.is_empty(), "u32::MAX is none");
        assert!(facts.get(10, MediaType::Tv).unwrap().franchise.is_empty());
    }

    /// A kind the producer grows later must not be silently folded into `other`.
    #[test]
    fn an_unknown_source_kind_is_ignored_not_guessed() {
        assert_eq!(SourceKinds::parse("book"), Some(SourceKinds::BOOK));
        assert_eq!(SourceKinds::parse("podcast"), None);
        assert_eq!(SourceKinds::parse(""), None);
    }

    #[test]
    fn reads_records_by_type_and_id_with_their_genres_mapped() {
        let facts = Facts::from_bytes(SAMPLE.as_bytes()).unwrap();
        assert_eq!(facts.len(), 3);
        let film = facts.get(1, MediaType::Movie).unwrap();
        assert_eq!(film.imdb_id, Some("tt0000001"));
        // An unmapped genre is simply not known; the map's own order is kept.
        assert_eq!(film.genres, vec![80, 18]);
        assert_eq!(film.makers, vec![1, 9], "a screenwriter is a maker, and one credited twice counts once");
        assert_eq!(film.cast, vec![2, 3], "a repeated statement counts once");
        assert_eq!(film.countries, vec![*b"US", *b"DK"], "countries are upper-cased, in the order given");
        assert_eq!(film.languages, vec![*b"sv"]);
        assert_eq!(film.franchise, vec![50, 51], "every series, in the file's order");
        assert_eq!(film.released, Some(Released { first_day: days_from_civil(2026, 9, 1), span_days: 1 }));

        // Movie 1 and series 1 are different titles.
        let series = facts.get(1, MediaType::Tv).unwrap();
        assert_eq!(series.genres, vec![878, 14], "a series-only genre is named as films'");
        assert_eq!(series.makers, vec![7]);
        assert_eq!(series.broadcasters, vec![80]);
        assert_eq!(series.countries, vec![*b"KR"]);
        assert_eq!(series.released.unwrap().span_days, 365);

        // Nothing known is nothing known, not an error.
        assert_eq!(facts.get(2, MediaType::Movie), Some(Record::default()));
    }

    #[test]
    fn a_title_is_found_by_its_imdb_id_within_its_type() {
        let facts = Facts::from_bytes(SAMPLE.as_bytes()).unwrap();
        assert_eq!(facts.tmdb_of_imdb(MediaType::Movie, "tt0000001"), Some(1));
        assert_eq!(facts.tmdb_of_imdb(MediaType::Tv, "tt0000001"), None, "the id names a film");
        assert_eq!(facts.tmdb_of_imdb(MediaType::Movie, "tt9999999"), None, "only the first id is kept");
    }

    #[test]
    fn reads_titles_and_the_people_credited_by_any_name() {
        let mut facts = Facts::from_bytes(SAMPLE.as_bytes()).unwrap();
        assert_eq!(facts.person(1), Some(&Person { name: "A Director".into(), tmdb_id: Some(11) }));
        assert_eq!(facts.people_named("a director"), vec![1]);
        assert_eq!(facts.people_named(&name_key("Bong Joon-ho")), vec![2], "an alias, however it is spelled");
        assert_eq!(
            facts.people_named(&name_key("기생충 배우")),
            vec![2],
            "a name in another script meets itself"
        );
        // Two people go by one name: both, the one with more titles first (a tie goes to the lower Q-id).
        assert_eq!(facts.people_named("lead actor"), vec![2, 7]);
        assert_eq!(facts.person(50), None, "a franchise is no person");
        assert!(facts.people_named("nobody").is_empty());
        // A title's other names are handed over once, the duplicate English title among its aliases left out.
        let titles = facts.take_titles();
        let names: Vec<&str> = titles[&(MediaType::Movie, 1)].iter().map(|name| &**name).collect();
        assert_eq!(names, vec!["One", "하나", "Uno"]);
        assert!(facts.take_titles().is_empty());
    }

    #[test]
    fn reads_the_gzipped_file_too_and_refuses_another_schema() {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(SAMPLE.as_bytes()).unwrap();
        assert_eq!(Facts::from_bytes(&gz.finish().unwrap()).unwrap().len(), 3);
        let next = SAMPLE.replacen(r#""schema": 1"#, r#""schema": 2"#, 1);
        assert!(Facts::from_bytes(next.as_bytes()).err().unwrap().contains("schema 2"));
    }

    #[test]
    fn dates_keep_their_precision() {
        assert_eq!(Released::parse("1999-03-31", "day").unwrap().first_day, 10_681);
        let month = Released::parse("2024-02-00", "month").unwrap();
        assert_eq!((month.first_day, month.span_days), (days_from_civil(2024, 2, 1), 29));
        let year = Released::parse("1999", "year").unwrap();
        assert_eq!(
            (year.first_day, year.span_days, year.year_of()),
            (days_from_civil(1999, 1, 1), 365, 1999)
        );
        assert_eq!(Released::parse("1999-02-30", "day"), None);
        assert_eq!(Released::parse("1999-03-31", "century"), None);
        assert_eq!(civil_year(days_from_civil(2000, 12, 31)), 2000);
        assert_eq!(civil_year(days_from_civil(1969, 1, 1)), 1969);
    }
}
