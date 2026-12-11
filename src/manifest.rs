//! The addon manifest: the `dataset` resource (the Den app's feature store) plus the `catalog` resource
//! (the streaming-service rows, which depend on `JW_PROVIDERS`) and, when something answers it, the `meta`
//! resource a stock Stremio client opens a title with (`stremio.rs`). serde serializes struct fields in
//! declaration order; the body feeds the fnv ETag, so its bytes must be stable for a given config.

use crate::catalog;
use crate::config::{Config, Region};
use crate::titles;
use serde::Serialize;

const DESCRIPTION: &str = "A map of the catalog: derived labels (genre / subgenre / mood) + semantic vectors the Den app downloads and refreshes, plus \"most popular\" streaming catalogs. Derived data only; catalog data from TMDB and Movie of the Night.";

#[derive(Serialize)]
struct BehaviorHints {
    configurable: bool,
    #[serde(rename = "configurationRequired")]
    configuration_required: bool,
}

#[derive(Serialize)]
struct CatalogExtra {
    name: &'static str,
    #[serde(rename = "isRequired")]
    is_required: bool,
    /// The values a client offers for the extra; omitted for a free one (`search`, `skip`, `country`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    options: Vec<String>,
}

impl CatalogExtra {
    fn free(name: &'static str, is_required: bool) -> Self {
        CatalogExtra { name, is_required, options: Vec::new() }
    }

    fn genre(is_required: bool, options: Vec<String>) -> Self {
        CatalogExtra { name: "genre", is_required, options }
    }
}

#[derive(Serialize)]
struct Catalog {
    #[serde(rename = "type")]
    type_: String,
    id: String,
    name: String,
    /// Den superset field: locale-neutral identity + args, with the same English as `name` as fallback.
    /// Stock Stremio clients ignore it and continue to read `name`.
    heading: crate::heading::Heading,
    // Declared only when region is `auto`: tells the client it may forward a `country` extra (the Den
    // app sends the device region). Omitted for a fixed-country install (country is baked into the URL).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    extra: Vec<CatalogExtra>,
    /// Den superset field: the TMDB watch-provider id this row is for (JustWatch's package id is the same
    /// number). Lets a client line the row up with TMDB's provider directory rather than parsing "Popular on
    /// Netflix". Stock Stremio clients ignore unknown catalog fields. Omitted for the cross-provider row.
    #[serde(rename = "denProviderId", skip_serializing_if = "Option::is_none")]
    den_provider_id: Option<i64>,
    /// EVERY id this service is known by. Ids are per-country (Prime is 119 in UY/FI, 9 in the US) and the
    /// manifest is country-agnostic for an `auto` install — it is fetched with no country extra — so a single
    /// id can't be right everywhere. A client matches on any of these.
    #[serde(rename = "denProviderIds", skip_serializing_if = "Vec::is_empty")]
    den_provider_ids: Vec<i64>,
}

/// One statement a data source's terms ask for wherever its data reaches people (den-spec attribution-v1): the whole
/// statement, the part of it that links, and where.
#[derive(Serialize)]
struct Attribution {
    text: &'static str,
    link: &'static str,
    url: &'static str,
}

const WIKIPEDIA: Attribution = Attribution {
    text: "Discovery data (subgenres, moods, and “more like this”) is derived from Wikipedia article text by Wikipedia contributors, used under CC BY-SA 4.0 and modified.",
    link: "CC BY-SA 4.0",
    url: "https://creativecommons.org/licenses/by-sa/4.0",
};
const TMDB: Attribution = Attribution {
    text: "This product uses the TMDB API but is not endorsed or certified by TMDB.",
    link: "TMDB",
    url: "https://www.themoviedb.org",
};
const MOVIE_OF_THE_NIGHT: Attribution = Attribution {
    text:
        "Streaming availability information is provided by Streaming Availability API by Movie of the Night.",
    link: "Streaming Availability API by Movie of the Night",
    url: "https://www.movieofthenight.com/about/api",
};
const JUSTWATCH: Attribution = Attribution {
    text: "Streaming availability by JustWatch.",
    link: "JustWatch",
    url: "https://www.justwatch.com",
};
const TVMAZE: Attribution = Attribution {
    text: "TV schedule data from TVmaze, used under CC BY-SA 4.0.",
    link: "TVmaze",
    url: "https://www.tvmaze.com",
};

#[derive(Serialize)]
struct Manifest {
    id: &'static str,
    version: &'static str,
    name: &'static str,
    description: &'static str,
    resources: Vec<&'static str>,
    types: Vec<&'static str>,
    #[serde(rename = "idPrefixes")]
    id_prefixes: Vec<&'static str>,
    catalogs: Vec<Catalog>,
    #[serde(rename = "behaviorHints")]
    behavior_hints: BehaviorHints,
    /// The sources this install's data comes from, credited by the client that shows it (den-spec attribution-v1).
    #[serde(rename = "denAttribution")]
    den_attribution: Vec<Attribution>,
    /// What this addon offers (den-spec capabilities-v1 §5), the name clients used to infer from `com.den.atlas`.
    /// Stock Stremio clients ignore it.
    #[serde(rename = "denCapabilities")]
    den_capabilities: [&'static str; 1],
}

/// `title_search` adds the fuzzy title-search catalogs (one per type, `search` required, so a client that
/// browses catalogs as rows skips them). `soon` adds each service's leaving and coming rows (Movie of the Night on).
/// `airing` credits TVmaze, whose schedules `/airing/tv/<tmdbId>` serves. `tmdb` credits TMDB, which atlas reads
/// when `TMDB_PROXY` names a proxy or the title search reads TMDB's daily export. `index` (`INDEX_QUERIES`) is what a
/// meta for an IMDb id and the provider rows' `genre` extra are answered from: `None` without them, and with them
/// the labels' vocabularies (`stremio::UNLOADED` while the indexes are not yet in memory, when the provider rows
/// offer the whole genre table and the mood and subgenre catalogs are not declared yet). `justwatch` credits
/// JustWatch, which only the New rows ask, and only with `JUSTWATCH_NEW_ROWS`.
///
/// With the labels loaded, a `Mood` and a `Subgenre` catalog are declared for each type. Each takes one REQUIRED
/// `genre` extra whose options are the labels: a stock Stremio client lists a catalog with a required extra under
/// Discover with a picker, and keeps it off its Board, where a row with nothing picked would be empty. `genre` is the
/// one extra every client renders as a picker. Asked with no label, the catalog answers no titles, which is what keeps
/// it out of the Den apps' browse rows (`handler::catalog::handle_taxonomy_catalog`).
///
/// The `meta` resource is declared when anything answers it: the store for the IMDb ids it holds, and the store or
/// the title search's export for the `tmdb:` ids the search catalog lists a title by when it knows no IMDb id.
/// `idPrefixes` names exactly the ids that meta answers; with no meta it stays `["tt"]`, what it has always said.
pub fn manifest_json(
    config: &Config,
    title_search: bool,
    soon: bool,
    airing: bool,
    taxonomy: Option<&crate::stremio::Taxonomy>,
    tmdb: bool,
    justwatch: bool,
) -> String {
    let index = taxonomy.is_some();
    // Region `auto` → each catalog accepts a `country` extra the app forwards; a fixed country needs none.
    let auto = config.region == Region::Auto;
    let mut catalogs: Vec<Catalog> = catalog::catalog_entries(&config.providers, soon)
        .into_iter()
        .map(|e| Catalog {
            type_: e.type_.to_owned(),
            id: e.id,
            name: e.name,
            heading: e.heading,
            den_provider_id: e.package_ids.first().copied(),
            den_provider_ids: e.package_ids.to_vec(),
            extra: {
                let mut extra = if auto { vec![CatalogExtra::free("country", false)] } else { Vec::new() };
                // Stremio pages a catalog with `skip`. Declaring none left a client paging on scroll asking
                // for the same first page forever, with nothing to tell it the row had ended.
                extra.push(CatalogExtra::free("skip", false));
                // Optional, so a client that sends none (the Den apps) gets the row as it always has.
                if let Some(taxonomy) = taxonomy {
                    let options = if taxonomy.is_loaded() {
                        taxonomy.genres.iter().map(|&name| name.to_owned()).collect()
                    } else {
                        crate::stremio::genre_options()
                    };
                    extra.push(CatalogExtra::genre(false, options));
                }
                extra
            },
        })
        .collect();
    if title_search {
        for type_ in ["movie", "series"] {
            catalogs.push(Catalog {
                type_: type_.to_owned(),
                id: titles::CATALOG_ID.to_owned(),
                name: titles::CATALOG_NAME.to_owned(),
                heading: crate::heading::Heading::fixed("atlas.catalog.titles", titles::CATALOG_NAME),
                extra: vec![CatalogExtra::free("search", true)],
                den_provider_id: None,
                den_provider_ids: Vec::new(),
            });
        }
    }
    if let Some(taxonomy) = taxonomy.filter(|taxonomy| taxonomy.is_loaded()) {
        for type_ in ["movie", "series"] {
            for (id, name, heading_id, mood) in [
                (crate::stremio::MOOD_CATALOG_ID, "Mood", "atlas.catalog.mood", true),
                (crate::stremio::SUBGENRE_CATALOG_ID, "Subgenre", "atlas.catalog.subgenre", false),
            ] {
                let labels = taxonomy.labels(mood);
                if labels.is_empty() {
                    continue;
                }
                catalogs.push(Catalog {
                    type_: type_.to_owned(),
                    id: id.to_owned(),
                    name: name.to_owned(),
                    heading: crate::heading::Heading::fixed(heading_id, name),
                    extra: vec![
                        CatalogExtra::genre(true, labels.to_vec()),
                        CatalogExtra::free("skip", false),
                    ],
                    den_provider_id: None,
                    den_provider_ids: Vec::new(),
                });
            }
        }
    }
    // The dataset is always derived from Wikipedia; the streaming rows credit only the sources this operator has on —
    // Movie of the Night's lists with its key, JustWatch's New rows when on and any provider is configured.
    let mut den_attribution = vec![WIKIPEDIA];
    if soon {
        den_attribution.push(MOVIE_OF_THE_NIGHT);
    }
    if justwatch && !config.providers.is_empty() {
        den_attribution.push(JUSTWATCH);
    }
    if airing {
        den_attribution.push(TVMAZE);
    }
    if tmdb || title_search {
        den_attribution.push(TMDB);
    }
    // Plain names only: the Den apps read `resources` as all strings or all objects, and a mix as neither.
    let meta = index || title_search;
    let mut resources = vec!["dataset", "catalog"];
    let mut id_prefixes = Vec::new();
    if meta {
        resources.push("meta");
    }
    if index || !meta {
        id_prefixes.push("tt");
    }
    if meta {
        id_prefixes.push("tmdb:");
    }
    let m = Manifest {
        id: "com.den.atlas",
        version: crate::release_version(),
        name: "Den Atlas",
        description: DESCRIPTION,
        // dataset = the Den app's feature store; catalog = public streaming-service rows; meta = a title
        // as the store describes it, for a stock Stremio client.
        resources,
        types: vec!["movie", "series"],
        id_prefixes,
        catalogs,
        // Configurable: /configure builds a `<region>_<providers>` install URL. Not *required* — a bare
        // …/manifest.json still serves the operator-default config, so existing installs keep working.
        behavior_hints: BehaviorHints { configurable: true, configuration_required: false },
        den_attribution,
        den_capabilities: ["dataset"],
    };
    serde_json::to_string(&m).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The manifest with TMDB and JustWatch off, which is what every test below that is not about their credits
    /// asks for.
    fn manifest_json(config: &Config, title_search: bool, soon: bool, airing: bool, index: bool) -> String {
        let taxonomy = index.then_some(&crate::stremio::UNLOADED);
        super::manifest_json(config, title_search, soon, airing, taxonomy, false, false)
    }

    /// A taxonomy as a loaded store gives one: two genres worth offering, two moods and three subgenres.
    fn taxonomy() -> crate::stremio::Taxonomy {
        crate::stremio::Taxonomy {
            genres: vec!["Animation", "Drama"],
            subgenres: ["Heist", "Space Opera", "Coming of Age"].map(str::to_owned).to_vec(),
            moods: ["Tense", "Cozy"].map(str::to_owned).to_vec(),
        }
    }

    /// TMDB's required sentence is in the manifest when atlas reads TMDB (a proxy, or the title search's export)
    /// and only then.
    #[test]
    fn credits_tmdb_only_when_atlas_reads_it() {
        let credits = |title_search: bool, tmdb: bool| -> Vec<String> {
            let json = super::manifest_json(
                &Config::default_config(),
                title_search,
                false,
                false,
                None,
                tmdb,
                false,
            );
            let v: serde_json::Value = serde_json::from_str(&json).unwrap();
            v["denAttribution"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let sentence = "This product uses the TMDB API but is not endorsed or certified by TMDB.";
        assert!(!credits(false, false).iter().any(|t| t.contains("TMDB")));
        assert!(credits(false, true).iter().any(|t| t == sentence));
        assert!(credits(true, false).iter().any(|t| t == sentence), "the title search reads TMDB's export");
        assert_eq!(credits(true, true).iter().filter(|t| t.contains("TMDB")).count(), 1, "credited once");
    }

    #[test]
    fn catalogs_publish_the_tmdb_provider_id() {
        let json = manifest_json(&Config::default_config(), false, false, false, false);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let cats = v["catalogs"].as_array().unwrap();
        let by = |id: &str| cats.iter().find(|c| c["id"] == id).unwrap_or_else(|| panic!("missing {id}"));
        // 8 is Netflix in BOTH JustWatch and TMDB — that shared id is the whole point of publishing it.
        assert_eq!(by("jw-nfx")["denProviderId"], 8);
        assert_eq!(by("jw-prv")["denProviderId"], 119, "Prime Video is 119, not the legacy 9");
        // The arrivals row points at the same service as its popular row.
        assert_eq!(by("jw-nfx-new")["denProviderId"], 8);
        // The cross-provider aggregate has no single provider, so the field is absent (not null).
        assert!(by(catalog::TRENDING_ID).get("denProviderId").is_none());
    }

    #[test]
    fn catalogs_publish_headings_beside_the_legacy_names() {
        let value: serde_json::Value =
            serde_json::from_str(&manifest_json(&Config::default_config(), true, true, false, false))
                .unwrap();
        let catalogs = value["catalogs"].as_array().unwrap();
        let by = |id: &str| {
            catalogs.iter().find(|catalog| catalog["id"] == id).unwrap_or_else(|| panic!("missing {id}"))
        };
        for catalog in catalogs {
            assert_eq!(catalog["heading"]["fallback"], catalog["name"]);
            assert!(catalog["heading"]["id"].as_str().is_some_and(|id| id.starts_with("atlas.catalog.")));
            assert!(catalog["heading"]["args"].is_object());
        }
        assert_eq!(by("jw-nfx")["heading"]["id"], "atlas.catalog.popular_on");
        assert_eq!(by("jw-nfx")["heading"]["args"], serde_json::json!({ "service": "Netflix" }));
        assert_eq!(by(titles::CATALOG_ID)["heading"]["id"], "atlas.catalog.titles");
        // Compatibility is deliberate: Stremio's required field is still present and byte-for-byte English.
        assert_eq!(by("jw-nfx")["name"], "Popular on Netflix");
        assert_eq!(by(titles::CATALOG_ID)["name"], titles::CATALOG_NAME);
    }

    /// Wikipedia always; Movie of the Night only with its lists on, and JustWatch only with its New rows on and a
    /// provider configured — an operator is never credited for a source they haven't turned on.
    #[test]
    fn credits_the_sources_this_install_uses() {
        let texts = |json: String| -> Vec<String> {
            let v: serde_json::Value = serde_json::from_str(&json).unwrap();
            v["denAttribution"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let with_motn = texts(manifest_json(&Config::default_config(), false, true, false, false));
        assert_eq!(with_motn.len(), 2);
        assert!(with_motn[0].contains("Wikipedia"));
        assert!(with_motn[1].contains("Movie of the Night"));
        assert!(
            !with_motn.iter().any(|t| t.contains("JustWatch")),
            "JustWatch is asked nothing: {with_motn:?}"
        );
        let justwatch =
            texts(super::manifest_json(&Config::default_config(), false, true, false, None, false, true));
        assert!(justwatch[2].contains("JustWatch"), "{justwatch:?}");
        let without = texts(manifest_json(&Config::default_config(), false, false, false, false));
        assert!(!without.iter().any(|t| t.contains("Movie of the Night")), "{without:?}");
        let none = Config { providers: Vec::new(), ..Config::default_config() };
        assert_eq!(texts(manifest_json(&none, false, false, false, false)).len(), 1, "Wikipedia alone");
        let none_justwatch = texts(super::manifest_json(&none, false, false, false, None, false, true));
        assert_eq!(none_justwatch.len(), 1, "no service rows, so nothing of JustWatch's is shown");
        let airing = texts(manifest_json(&none, false, false, true, false));
        assert_eq!(airing.len(), 2);
        assert!(airing[1].contains("TVmaze") && airing[1].contains("CC BY-SA 4.0"), "{airing:?}");
        // Each link is a part of its statement, so a client can find it there.
        let v: serde_json::Value =
            serde_json::from_str(&manifest_json(&Config::default_config(), false, true, true, false))
                .unwrap();
        for a in v["denAttribution"].as_array().unwrap() {
            assert!(a["text"].as_str().unwrap().contains(a["link"].as_str().unwrap()), "{a}");
        }
    }

    /// `meta` is declared only when something answers it, as a plain name like the others, and `idPrefixes` names
    /// the ids it answers: IMDb ids from the store, `tmdb:` ids from the store or the title search's export.
    #[test]
    fn meta_and_its_id_prefixes_follow_what_answers_them() {
        let declared = |title_search: bool, index: bool| {
            let v: serde_json::Value = serde_json::from_str(&manifest_json(
                &Config::default_config(),
                title_search,
                false,
                false,
                index,
            ))
            .unwrap();
            let names = |key: &str| -> Vec<String> {
                v[key].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_owned()).collect()
            };
            (names("resources"), names("idPrefixes"))
        };
        assert_eq!(declared(false, false), (vec!["dataset".into(), "catalog".into()], vec!["tt".into()]));
        let full =
            (vec!["dataset".into(), "catalog".into(), "meta".into()], vec!["tt".into(), "tmdb:".into()]);
        assert_eq!(declared(true, true), full);
        assert_eq!(declared(false, true), full);
        assert_eq!(
            declared(true, false),
            (vec!["dataset".into(), "catalog".into(), "meta".into()], vec!["tmdb:".into()]),
            "without the store an IMDb id has no meta here"
        );
    }

    /// The provider rows take an optional `genre` with the labels' genres as options when the indexes are on, and
    /// no `genre` without them; the title search never takes one.
    #[test]
    fn provider_rows_take_an_optional_genre_with_the_indexes() {
        let catalogs = |index: bool| {
            let v: serde_json::Value =
                serde_json::from_str(&manifest_json(&Config::default_config(), true, true, false, index))
                    .unwrap();
            v["catalogs"].as_array().unwrap().clone()
        };
        for catalog in catalogs(true) {
            let genre = catalog["extra"].as_array().unwrap().iter().find(|e| e["name"] == "genre").cloned();
            if catalog["id"] == titles::CATALOG_ID {
                assert!(genre.is_none(), "{catalog}");
                continue;
            }
            let genre = genre.unwrap_or_else(|| panic!("no genre on {}", catalog["id"]));
            assert_eq!(genre["isRequired"], false, "a client sending none still gets the row");
            let options = genre["options"].as_array().unwrap();
            assert_eq!(options.len(), crate::recommend::GENRE_NAMES.len());
            assert!(options.contains(&serde_json::json!("Drama")));
        }
        for catalog in catalogs(false) {
            assert!(!catalog["extra"].as_array().unwrap().iter().any(|e| e["name"] == "genre"), "{catalog}");
        }
        // A free extra carries no options key at all.
        let skip =
            &catalogs(true)[0]["extra"].as_array().unwrap().iter().find(|e| e["name"] == "skip").cloned();
        assert!(skip.as_ref().unwrap().get("options").is_none());
    }

    /// With the labels loaded, the provider rows offer the genres the labels use, and a Mood and a Subgenre catalog
    /// per type take one required `genre` extra of the labels, most populated first, and page with `skip`. Without
    /// the labels (no index, or the indexes not yet in memory) there are none of them.
    #[test]
    fn taxonomy_catalogs_take_a_required_genre_of_the_labels() {
        let taxonomy = taxonomy();
        let v: serde_json::Value = serde_json::from_str(&super::manifest_json(
            &Config::default_config(),
            true,
            false,
            false,
            Some(&taxonomy),
            false,
            false,
        ))
        .unwrap();
        let catalogs = v["catalogs"].as_array().unwrap();
        let extra = |catalog: &serde_json::Value, name: &str| {
            catalog["extra"].as_array().unwrap().iter().find(|e| e["name"] == name).cloned()
        };
        let options = |extra: &serde_json::Value| -> Vec<String> {
            extra["options"].as_array().unwrap().iter().map(|o| o.as_str().unwrap().to_owned()).collect()
        };
        for (id, heading, labels) in [
            (crate::stremio::MOOD_CATALOG_ID, "atlas.catalog.mood", &taxonomy.moods),
            (crate::stremio::SUBGENRE_CATALOG_ID, "atlas.catalog.subgenre", &taxonomy.subgenres),
        ] {
            let found: Vec<&serde_json::Value> = catalogs.iter().filter(|c| c["id"] == id).collect();
            assert_eq!(
                found.iter().map(|c| c["type"].as_str().unwrap()).collect::<Vec<_>>(),
                ["movie", "series"]
            );
            for catalog in found {
                let genre = extra(catalog, "genre").expect("a genre extra");
                assert_eq!(genre["isRequired"], true, "kept off a client's Board, listed under Discover");
                assert_eq!(&options(&genre), labels);
                assert_eq!(extra(catalog, "skip").unwrap()["isRequired"], false, "paged by skip");
                assert_eq!(catalog["heading"]["id"], heading);
                assert_eq!(catalog["heading"]["fallback"], catalog["name"]);
                assert!(catalog.get("denProviderIds").is_none() && catalog.get("denProviderId").is_none());
            }
        }
        // The provider rows' own genre extra is the genres the labels use, still optional.
        let nfx = catalogs.iter().find(|c| c["id"] == "jw-nfx").unwrap();
        let genre = extra(nfx, "genre").unwrap();
        assert_eq!(genre["isRequired"], false);
        assert_eq!(options(&genre), ["Animation", "Drama"]);

        for taxonomy in [None, Some(&crate::stremio::UNLOADED)] {
            let v: serde_json::Value = serde_json::from_str(&super::manifest_json(
                &Config::default_config(),
                true,
                false,
                false,
                taxonomy,
                false,
                false,
            ))
            .unwrap();
            assert!(
                !v["catalogs"].as_array().unwrap().iter().any(|c| c["id"]
                    .as_str()
                    .is_some_and(|id| crate::stremio::taxonomy_catalog_is_mood(id).is_some())),
                "no labels to offer"
            );
        }
    }

    /// den-spec capabilities-v1 §5: `["dataset"]` whatever the config, and nothing else in the manifest changes —
    /// every key a client from before the field reads is still there.
    #[test]
    fn declares_the_dataset_capability_beside_the_existing_keys() {
        for (title_search, soon, airing, index) in [(false, false, false, false), (true, true, true, true)] {
            let v: serde_json::Value = serde_json::from_str(&manifest_json(
                &Config::default_config(),
                title_search,
                soon,
                airing,
                index,
            ))
            .unwrap();
            assert_eq!(v["denCapabilities"], serde_json::json!(["dataset"]));
            assert_eq!(v["id"], "com.den.atlas");
            let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "behaviorHints",
                    "catalogs",
                    "denAttribution",
                    "denCapabilities",
                    "description",
                    "id",
                    "idPrefixes",
                    "name",
                    "resources",
                    "types",
                    "version"
                ]
            );
        }
    }

    /// Title search is declared only when on, as a required `search` extra per type — required, so a
    /// client that shows catalogs as rows (the tvOS app's Browse) never tries to render it as one.
    #[test]
    fn title_search_catalogs_are_declared_only_when_on() {
        let off = manifest_json(&Config::default_config(), false, false, false, false);
        assert!(!off.contains(titles::CATALOG_ID));
        let on: serde_json::Value =
            serde_json::from_str(&manifest_json(&Config::default_config(), true, false, false, false))
                .unwrap();
        let search: Vec<&serde_json::Value> =
            on["catalogs"].as_array().unwrap().iter().filter(|c| c["id"] == titles::CATALOG_ID).collect();
        assert_eq!(search.len(), 2);
        assert_eq!(search[0]["type"], "movie");
        assert_eq!(search[1]["type"], "series");
        assert_eq!(search[0]["extra"][0]["name"], "search");
        assert_eq!(search[0]["extra"][0]["isRequired"], true);
    }
}
