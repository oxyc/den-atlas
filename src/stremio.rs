//! What a stock Stremio client reads from atlas beyond its catalogs: the `meta` resource, and the `genre` extra the
//! provider catalogs take.
//!
//! A meta is built from the store alone — the card's name and year, the labels' genre and the Wikidata facts'
//! genres and credits — so it carries nothing of TMDB's: no poster and no prose (`tos.rs` refuses the latter at the
//! boundary anyway). A title the store does not hold is answered by name only, from Wikidata's names or the title
//! search's daily export, so a `tmdb:` id the search catalog listed always opens.

use crate::queries::Indexes;
use den_index::MediaType;
use serde_json::{json, Value};

type Key = (MediaType, u32);

/// A meta id as atlas answers it: an IMDb id, or `tmdb:<n>` for a title atlas knows no IMDb id for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MetaId<'a> {
    Imdb(&'a str),
    Tmdb(u32),
}

impl<'a> MetaId<'a> {
    pub fn parse(id: &'a str) -> Option<Self> {
        if crate::handler::valid_imdb(id) {
            return Some(MetaId::Imdb(id));
        }
        id.strip_prefix("tmdb:")?.parse().ok().filter(|&n| n > 0).map(MetaId::Tmdb)
    }
}

/// The `genre` extra's options with no store to read them from: the whole genre vocabulary, the names a meta's
/// `genres` use.
pub fn genre_options() -> Vec<String> {
    crate::recommend::GENRE_NAMES.iter().map(|&(name, _)| name.to_owned()).collect()
}

/// The `id` of the catalog a stock client browses the moods by, and the one it browses the subgenres by.
pub const MOOD_CATALOG_ID: &str = "den-mood";
pub const SUBGENRE_CATALOG_ID: &str = "den-subgenre";

/// Which label family a taxonomy catalog `id` browses: `Some(true)` for moods, `Some(false)` for subgenres.
pub fn taxonomy_catalog_is_mood(id: &str) -> Option<bool> {
    match id {
        MOOD_CATALOG_ID => Some(true),
        SUBGENRE_CATALOG_ID => Some(false),
        _ => None,
    }
}

/// The vocabularies a stock Stremio client picks from, read off the labels: the primary genres the labels use, and
/// every subgenre and every mood, most populated first (a client that must pick one starts on the first).
///
/// All three are empty for `UNLOADED`.
#[derive(Debug, Default)]
pub struct Taxonomy {
    pub genres: Vec<&'static str>,
    pub subgenres: Vec<String>,
    pub moods: Vec<String>,
}

/// What the manifest offers while the indexes are not in memory.
pub static UNLOADED: Taxonomy = Taxonomy { genres: Vec::new(), subgenres: Vec::new(), moods: Vec::new() };

impl Taxonomy {
    pub fn of(plot: &den_index::Index) -> Self {
        // The labels' primary genre is one of `GENRE_NAMES`; a name no title carries is not offered, and Animation
        // stays because the labels flag it separately (`animated`) rather than as a primary genre.
        let used: Vec<&str> = plot.primary_genre_counts().into_iter().map(|(name, _)| name).collect();
        let mut genres: Vec<&'static str> = crate::recommend::GENRE_NAMES
            .iter()
            .map(|&(name, _)| name)
            .filter(|&name| name == "Animation" || used.contains(&name))
            .collect();
        if genres.len() <= 1 {
            // Labels with no primary genres at all: the table is the only vocabulary there is.
            genres = crate::recommend::GENRE_NAMES.iter().map(|&(name, _)| name).collect();
        }
        Taxonomy {
            genres,
            subgenres: plot.subgenre_labels().into_iter().map(str::to_owned).collect(),
            moods: plot.mood_labels().into_iter().map(str::to_owned).collect(),
        }
    }

    /// Whether the indexes this was read from were in memory.
    pub fn is_loaded(&self) -> bool {
        !self.genres.is_empty()
    }

    /// The labels of one family.
    pub fn labels(&self, mood: bool) -> &[String] {
        if mood {
            &self.moods
        } else {
            &self.subgenres
        }
    }
}

/// The name a title's card gives it, if the store holds one.
pub fn card_title(indexes: &Indexes, key: Key) -> Option<&str> {
    Some(indexes.cards.as_ref()?.get(&key)?.title)
}

/// A title as a catalog row (`catalog::render_metas`): keyed by its IMDb id where the store has one, else by
/// `tmdb:<id>` which atlas's own meta answers, with its card's name, year and TMDB poster path. `None` for a title
/// with no card, which has no name to show. `rank` is its place in the row.
pub fn catalog_item(indexes: &Indexes, key: Key, rank: usize) -> Option<crate::justwatch::TrendingItem> {
    let (media_type, id) = key;
    let card = indexes.cards.as_ref()?.get(&key)?;
    let imdb = indexes
        .store
        .store
        .imdb_id(media_type, id)
        .filter(|imdb| crate::handler::valid_imdb(imdb))
        .map_or_else(|| format!("tmdb:{id}"), str::to_owned);
    Some(crate::justwatch::TrendingItem {
        imdb,
        moviedb: Some(i64::from(id)),
        title: card.title.to_owned(),
        rank,
        year: card.year,
        at: None,
        poster: card.poster_path.map(str::to_owned),
    })
}

/// A title's genres by name: the labels' primary genre first, then animation and the facts' genres.
fn genre_names(indexes: &Indexes, key: Key) -> Vec<&'static str> {
    crate::plotrows::genres(indexes, key).into_iter().filter_map(crate::recommend::genre_name).collect()
}

/// Whether a title carries `genre` (one of `genre_options`) by any of the names `genre_names` gives it.
fn has_genre(indexes: &Indexes, key: Key, genre: &str) -> bool {
    genre_names(indexes, key).contains(&genre)
}

/// A catalog body cut to the metas whose title carries `genre`. A meta is matched by its `moviedb_id`, so one
/// without it, or of a title the store does not label, is left out; so is everything without the indexes, which
/// is when the manifest declares no `genre` extra at all.
pub fn filter_genre(body: &str, type_: &str, indexes: Option<&Indexes>, genre: &str) -> String {
    let media_type = if type_ == "series" { MediaType::Tv } else { MediaType::Movie };
    let Ok(mut parsed) = serde_json::from_str::<Value>(body) else { return r#"{"metas":[]}"#.to_owned() };
    if let Some(metas) = parsed.get_mut("metas").and_then(Value::as_array_mut) {
        metas.retain(|meta| {
            let id = meta.get("moviedb_id").and_then(Value::as_u64).and_then(|id| u32::try_from(id).ok());
            matches!((indexes, id), (Some(indexes), Some(id)) if has_genre(indexes, (media_type, id), genre))
        });
    }
    parsed.to_string()
}

/// A link a Stremio client shows on the detail page under `category`, opening a search for `name`.
fn link(name: &str, category: &str) -> Value {
    let encoded: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    json!({ "name": name, "category": category, "url": format!("stremio:///search?search={encoded}") })
}

/// `/meta/<type>/<id>.json`'s `meta`, or `None` when atlas knows nothing of the title. `id` is echoed as asked,
/// which is what a client matches the answer to.
pub fn meta_json(
    indexes: Option<&Indexes>,
    export: Option<&den_titlesearch::TitleIndex>,
    media_type: MediaType,
    id: &str,
    asked: MetaId<'_>,
) -> Option<Value> {
    let tmdb_id = match asked {
        MetaId::Imdb(imdb) => indexes?.facts.as_ref()?.tmdb_of_imdb(media_type, imdb)?,
        MetaId::Tmdb(tmdb_id) => tmdb_id,
    };
    let key = (media_type, tmdb_id);
    let stremio_type = if media_type == MediaType::Tv { "series" } else { "movie" };
    if let Some(meta) = indexes.and_then(|indexes| stored_meta(indexes, key, id, stremio_type)) {
        return Some(meta);
    }
    // A title the store has no card for is named, where anything names it, and nothing more.
    let (name, year) = indexes.and_then(|indexes| wikidata_name(indexes, key)).or_else(|| {
        let kind = match media_type {
            MediaType::Movie => den_titlesearch::MediaType::Movie,
            MediaType::Tv => den_titlesearch::MediaType::Tv,
        };
        Some((export?.title_of(kind, tmdb_id)?.to_owned(), None))
    })?;
    let mut meta = json!({ "id": id, "type": stremio_type, "name": name, "moviedb_id": tmdb_id });
    if let Some(year) = year {
        meta["releaseInfo"] = json!(year.to_string());
    }
    Some(meta)
}

/// The full meta, for a title the store has a card for.
fn stored_meta(indexes: &Indexes, key: Key, id: &str, stremio_type: &str) -> Option<Value> {
    let (media_type, tmdb_id) = key;
    let card = indexes.cards.as_ref()?.get(&key)?;
    let genres = genre_names(indexes, key);
    let mut meta = json!({ "id": id, "type": stremio_type, "name": card.title, "genres": genres });
    let mut links: Vec<Value> = genres.iter().map(|genre| link(genre, "Genres")).collect();
    let record = indexes.facts.as_ref().and_then(|facts| facts.get(tmdb_id, media_type).map(|r| (facts, r)));
    // A series' years run to its end where Wikidata gives one; an end left out is unknown, not "still airing".
    let ended = record.and_then(|(_, r)| r.ended).map(|e| e.year_of());
    match (card.year, ended) {
        (Some(start), Some(end)) if media_type == MediaType::Tv => {
            meta["releaseInfo"] = json!(format!("{start}–{end}"));
        }
        (Some(start), _) => meta["releaseInfo"] = json!(start.to_string()),
        _ => {}
    }
    if let Some((facts, record)) = record {
        if let Some(imdb) = record.imdb_id {
            meta["imdb_id"] = json!(imdb);
            // A film's streams are asked for by its video id, the meta id unless this says otherwise; a
            // `tmdb:` id would reach no stream addon.
            if media_type == MediaType::Movie && id != imdb {
                meta["behaviorHints"] = json!({ "defaultVideoId": imdb });
            }
        }
        if let Some(minutes) = record.runtime_minutes {
            meta["runtime"] = json!(format!("{minutes} min"));
        }
        let view = indexes.store.view();
        let qids = view.column::<u32>("ent_qid").unwrap_or(&[]);
        let row = indexes.store.store.row_of(media_type, tmdb_id).map(den_store::Row);
        // The three credits `makers` is the union of, each under its own heading; a store written before them
        // gives none.
        for (list, category) in
            [(view.directors(), "Directors"), (view.writers(), "Writers"), (view.creators(), "Creators")]
        {
            let (Ok(list), Some(row)) = (list, row) else { continue };
            for &at in list.get(row) {
                if let Some(person) = qids.get(at as usize).and_then(|&qid| facts.person(qid)) {
                    links.push(link(&person.name, category));
                }
            }
        }
        for person in record.cast.iter().take(crate::plotrows::FACTS_CAST).filter_map(|&q| facts.person(q)) {
            links.push(link(&person.name, "Cast"));
        }
    }
    meta["links"] = json!(links);
    meta["moviedb_id"] = json!(tmdb_id);
    Some(meta)
}

/// Wikidata's name and year for a title the store has no card for (the store's optional `wd_name_*` sections).
fn wikidata_name(indexes: &Indexes, (media_type, tmdb_id): Key) -> Option<(String, Option<i64>)> {
    let view = indexes.store.view();
    let (names, strings) = (view.wikidata_names().ok()?, view.strings().ok()?);
    let name = names.get(u8::from(media_type == MediaType::Tv), tmdb_id)?;
    Some((strings.get(name.title)?.to_owned(), name.year.map(i64::from)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_ids_are_imdb_or_tmdb() {
        assert_eq!(MetaId::parse("tt0133093"), Some(MetaId::Imdb("tt0133093")));
        assert_eq!(MetaId::parse("tmdb:603"), Some(MetaId::Tmdb(603)));
        for bad in ["tmdb:0", "tmdb:x", "tmdb:", "tt", "603", "kitsu:1", "tt12a"] {
            assert_eq!(MetaId::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_link_opens_a_search_for_its_name() {
        let l = link("Bong Joon-ho & co", "Directors");
        assert_eq!(l["url"], "stremio:///search?search=Bong%20Joon-ho%20%26%20co");
        assert_eq!(l["category"], "Directors");
        assert_eq!(l["name"], "Bong Joon-ho & co");
    }

    #[test]
    fn every_genre_option_names_a_genre_id() {
        let options = genre_options();
        assert!(options.iter().any(|o| o == "Drama") && options.iter().any(|o| o == "Science Fiction"));
        for option in &options {
            let id = crate::recommend::genre_named(option).unwrap();
            assert_eq!(crate::recommend::genre_name(id), Some(option.as_str()));
        }
    }
}
