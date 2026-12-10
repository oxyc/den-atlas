//! TMDB's lists behind the service rows (docs/CATALOG.md): what is popular on a service in a country
//! (`/discover` with a watch-provider filter), the week's trending titles (`/trending`), which services stream a
//! title where (`/{movie,tv}/{id}/watch/providers`), and a service's recent releases (`/discover` by release date).
//!
//! TMDB's rules hold here as they do in `tmdb.rs`: these values only order and filter rows at runtime. They are
//! never fed into an embedding, anything learned, or a prompt, and never leave the box. What is kept here is kept in
//! memory for hours (`CatalogState` keeps the rendered rows, which `cache.rs` drops at six months).
//!
//! Everything is asked of den-edge's TMDB proxy (`TMDB_PROXY`), one question at a time and paced (`PACE`), so the
//! rows and `tmdb.rs`'s sweep stay inside the proxy's allowance for one address together.

use crate::justwatch::ObjectType;
use crate::util::lock;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One title from a TMDB list.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub tmdb: u32,
    pub title: String,
    pub year: Option<i64>,
    /// TMDB's poster path, `/abc.jpg`.
    pub poster: Option<String>,
}

/// One page of a TMDB list, and how many pages the list has.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub titles: Vec<Listed>,
    pub total_pages: u32,
}

/// The order a service's titles are listed in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Order {
    /// Most popular first.
    Popular,
    /// Released (films) or first aired (series) most recently first, nothing after `today` (`YYYY-MM-DD`).
    Recent,
}

/// What TMDB is asked. `providers` are TMDB watch-provider ids, any of which counts.
#[derive(Clone, Copy)]
pub struct Discover<'a> {
    pub obj: ObjectType,
    pub providers: &'a [i64],
    pub country: &'a str,
    pub order: Order,
    pub today: &'a str,
}

/// The source seam: den-edge's proxy in production, a fake in tests.
#[async_trait]
pub trait RowSource: Send + Sync {
    /// One page (from 1) of a service's titles in a country, streamed with a subscription.
    async fn discover(&self, query: Discover<'_>, page: u32) -> Result<Page, ()>;
    /// One page (from 1) of the week's trending titles of one type.
    async fn trending(&self, obj: ObjectType, page: u32) -> Result<Page, ()>;
    /// Which services stream the title with a subscription, by country: `country -> provider ids`.
    async fn flatrate(&self, obj: ObjectType, tmdb: u32) -> Result<HashMap<String, Vec<i64>>, ()>;
}

/// The most pages TMDB serves of one list.
pub const PAGE_CAP: u32 = 500;
/// Between two questions: 80 a minute. With `tmdb.rs`'s 30 that stays under den-edge's 120 per address.
const PACE: Duration = Duration::from_millis(750);
const TIMEOUT: Duration = Duration::from_secs(15);

pub struct Proxy {
    client: reqwest::Client,
    /// Up to and excluding `/3`.
    base: String,
    /// When the next question may go, so questions leave no faster than `PACE` whoever asks them.
    next: tokio::sync::Mutex<Instant>,
}

impl Proxy {
    pub fn new(base: &str) -> Result<Proxy, reqwest::Error> {
        Ok(Proxy {
            client: reqwest::Client::builder().timeout(TIMEOUT).build()?,
            base: base.trim_end_matches('/').to_owned(),
            next: tokio::sync::Mutex::new(Instant::now()),
        })
    }

    async fn ask(&self, path_and_query: &str) -> Result<serde_json::Value, ()> {
        {
            let mut next = self.next.lock().await;
            let wait = next.saturating_duration_since(Instant::now());
            tokio::time::sleep(wait).await;
            *next = Instant::now() + PACE;
        }
        let url = format!("{}/3{path_and_query}", self.base);
        let response =
            self.client.get(&url).header("accept", "application/json").send().await.map_err(|e| {
                crate::util::log_throttled!("tmdb rows: {path_and_query}: {e}");
            })?;
        let status = response.status();
        if !status.is_success() {
            crate::util::log_throttled!("tmdb rows: {path_and_query}: HTTP {status}");
            return Err(());
        }
        response.json().await.map_err(|e| {
            crate::util::log_throttled!("tmdb rows: {path_and_query}: unreadable answer ({e})");
        })
    }
}

fn kind(obj: ObjectType) -> &'static str {
    match obj {
        ObjectType::Movie => "movie",
        ObjectType::Show => "tv",
    }
}

/// The `/discover` path for a query's page.
pub fn discover_path(query: Discover<'_>, page: u32) -> String {
    let providers: Vec<String> = query.providers.iter().map(i64::to_string).collect();
    let mut path = format!(
        "/discover/{}?include_adult=false&page={page}&watch_region={}&with_watch_providers={}\
         &with_watch_monetization_types=flatrate",
        kind(query.obj),
        query.country,
        providers.join("%7C"),
    );
    let date = match query.obj {
        ObjectType::Movie => "primary_release_date",
        ObjectType::Show => "first_air_date",
    };
    match query.order {
        Order::Popular => path.push_str("&sort_by=popularity.desc"),
        Order::Recent => path.push_str(&format!("&sort_by={date}.desc&{date}.lte={}", query.today)),
    }
    path
}

/// A list answer as a page; titles without an id or a name are left out.
pub fn page_of(body: &serde_json::Value) -> Page {
    let titles = body["results"]
        .as_array()
        .map(|results| {
            results
                .iter()
                .filter_map(|r| {
                    let tmdb = u32::try_from(r["id"].as_u64()?).ok()?;
                    let title = r["title"].as_str().or_else(|| r["name"].as_str())?.to_owned();
                    let date = r["release_date"].as_str().or_else(|| r["first_air_date"].as_str());
                    let year = date.and_then(|d| d.get(..4)).and_then(|y| y.parse().ok());
                    let poster = r["poster_path"].as_str().filter(|p| p.starts_with('/')).map(str::to_owned);
                    Some(Listed { tmdb, title, year, poster })
                })
                .collect()
        })
        .unwrap_or_default();
    let total_pages = body["total_pages"].as_u64().map_or(0, |n| n.min(u64::from(PAGE_CAP)) as u32);
    Page { titles, total_pages }
}

/// A `/watch/providers` answer as `country -> subscription provider ids`.
pub fn flatrate_of(body: &serde_json::Value) -> HashMap<String, Vec<i64>> {
    body["results"]
        .as_object()
        .map(|countries| {
            countries
                .iter()
                .map(|(country, offers)| {
                    let ids = offers["flatrate"]
                        .as_array()
                        .map(|f| f.iter().filter_map(|p| p["provider_id"].as_i64()).collect())
                        .unwrap_or_default();
                    (country.clone(), ids)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[async_trait]
impl RowSource for Proxy {
    async fn discover(&self, query: Discover<'_>, page: u32) -> Result<Page, ()> {
        self.ask(&discover_path(query, page)).await.map(|body| page_of(&body))
    }

    async fn trending(&self, obj: ObjectType, page: u32) -> Result<Page, ()> {
        self.ask(&format!("/trending/{}/week?page={page}", kind(obj))).await.map(|body| page_of(&body))
    }

    async fn flatrate(&self, obj: ObjectType, tmdb: u32) -> Result<HashMap<String, Vec<i64>>, ()> {
        self.ask(&format!("/{}/{tmdb}/watch/providers", kind(obj))).await.map(|body| flatrate_of(&body))
    }
}

/// Answers kept for a while, so a row built again deeper, or for another household, asks only what it lacks.
struct Kept<V> {
    ttl: Duration,
    cap: usize,
    map: Mutex<HashMap<String, (Instant, V)>>,
}

impl<V: Clone> Kept<V> {
    fn new(ttl: Duration, cap: usize) -> Self {
        Kept { ttl, cap, map: Mutex::new(HashMap::new()) }
    }

    fn get(&self, key: &str) -> Option<V> {
        lock(&self.map).get(key).filter(|(at, _)| at.elapsed() < self.ttl).map(|(_, v)| v.clone())
    }

    fn put(&self, key: String, value: V) {
        let mut map = lock(&self.map);
        if map.len() >= self.cap && !map.contains_key(&key) {
            let ttl = self.ttl;
            map.retain(|_, (at, _)| at.elapsed() < ttl);
            if map.len() >= self.cap {
                if let Some(oldest) = map.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
        }
        map.insert(key, (Instant::now(), value));
    }
}

/// How long a title's services are believed: availability changes from one day to the next.
const OFFERS_TTL: Duration = Duration::from_secs(24 * 3600);

/// The source with what it answered kept: pages for the rows' TTL, a title's services for a day.
pub struct Rows {
    source: Arc<dyn RowSource>,
    pages: Kept<Arc<Page>>,
    offers: Kept<Arc<HashMap<String, Vec<i64>>>>,
}

impl Rows {
    pub fn new(source: Arc<dyn RowSource>, ttl: Duration) -> Rows {
        Rows { source, pages: Kept::new(ttl, 8_000), offers: Kept::new(OFFERS_TTL, 40_000) }
    }

    pub async fn discover(&self, query: Discover<'_>, page: u32) -> Result<Arc<Page>, ()> {
        let key = discover_path(query, page);
        if let Some(kept) = self.pages.get(&key) {
            return Ok(kept);
        }
        let page = Arc::new(self.source.discover(query, page).await?);
        self.pages.put(key, Arc::clone(&page));
        Ok(page)
    }

    pub async fn trending(&self, obj: ObjectType, page: u32) -> Result<Arc<Page>, ()> {
        let key = format!("/trending/{}/week?page={page}", kind(obj));
        if let Some(kept) = self.pages.get(&key) {
            return Ok(kept);
        }
        let page = Arc::new(self.source.trending(obj, page).await?);
        self.pages.put(key, Arc::clone(&page));
        Ok(page)
    }

    /// Whether the title streams with a subscription on any of `providers` in `country`.
    pub async fn streams_on(
        &self,
        obj: ObjectType,
        tmdb: u32,
        country: &str,
        providers: &[i64],
    ) -> Result<bool, ()> {
        let key = format!("{}/{tmdb}", kind(obj));
        let offers = match self.offers.get(&key) {
            Some(kept) => kept,
            None => {
                let offers = Arc::new(self.source.flatrate(obj, tmdb).await?);
                self.offers.put(key, Arc::clone(&offers));
                offers
            }
        };
        let country = country.to_ascii_uppercase();
        Ok(offers.get(&country).is_some_and(|ids| ids.iter().any(|id| providers.contains(id))))
    }
}

/// A TMDB that answers from what a test gives it and notes every question, for the catalog's and the routes' tests.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    pub struct Fake {
        /// The pages of every service's popular list, and of its recent releases.
        pub popular: Vec<Vec<Listed>>,
        pub recent: Vec<Vec<Listed>>,
        /// The pages of the week's trending titles.
        pub trending: Vec<Vec<Listed>>,
        /// Where each title streams with a subscription: `country -> provider ids`.
        pub offers: HashMap<u32, HashMap<String, Vec<i64>>>,
        /// Every `/discover` names one title instead, its TMDB id the first provider asked for.
        pub by_service: bool,
        /// Every question fails while set.
        pub fail: AtomicBool,
        /// Titles whose services cannot be read.
        pub fail_offers: HashSet<u32>,
        /// How long each answer takes.
        pub dwell: Duration,
        /// Every question, as the path den-edge's proxy would be asked.
        pub asked: Mutex<Vec<String>>,
    }

    pub fn listed(tmdb: u32, title: &str) -> Listed {
        Listed { tmdb, title: title.to_owned(), year: None, poster: Some(format!("/{tmdb}.jpg")) }
    }

    impl Fake {
        pub fn asked(&self) -> Vec<String> {
            lock(&self.asked).clone()
        }

        async fn note(&self, path: String) -> Result<(), ()> {
            lock(&self.asked).push(path);
            tokio::time::sleep(self.dwell).await;
            if self.fail.load(Ordering::SeqCst) {
                return Err(());
            }
            Ok(())
        }
    }

    fn page_from(pages: &[Vec<Listed>], page: u32) -> Page {
        let titles = pages.get(page as usize - 1).cloned().unwrap_or_default();
        Page { titles, total_pages: pages.len() as u32 }
    }

    #[async_trait]
    impl RowSource for Fake {
        async fn discover(&self, query: Discover<'_>, page: u32) -> Result<Page, ()> {
            self.note(discover_path(query, page)).await?;
            if self.by_service {
                let tmdb = query.providers[0] as u32;
                return Ok(Page { titles: vec![listed(tmdb, &tmdb.to_string())], total_pages: 1 });
            }
            Ok(match query.order {
                Order::Popular => page_from(&self.popular, page),
                Order::Recent => page_from(&self.recent, page),
            })
        }

        async fn trending(&self, obj: ObjectType, page: u32) -> Result<Page, ()> {
            self.note(format!("/trending/{}/week?page={page}", kind(obj))).await?;
            Ok(page_from(&self.trending, page))
        }

        async fn flatrate(&self, obj: ObjectType, tmdb: u32) -> Result<HashMap<String, Vec<i64>>, ()> {
            self.note(format!("/{}/{tmdb}/watch/providers", kind(obj))).await?;
            if self.fail_offers.contains(&tmdb) {
                return Err(());
            }
            Ok(self.offers.get(&tmdb).cloned().unwrap_or_default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_discover_query_names_the_services_country_and_order() {
        let q = Discover {
            obj: ObjectType::Movie,
            providers: &[350, 2552],
            country: "UY",
            order: Order::Popular,
            today: "2026-12-10",
        };
        assert_eq!(
            discover_path(q, 2),
            "/discover/movie?include_adult=false&page=2&watch_region=UY&with_watch_providers=350%7C2552\
             &with_watch_monetization_types=flatrate&sort_by=popularity.desc"
        );
        let recent = Discover { obj: ObjectType::Show, order: Order::Recent, ..q };
        assert!(
            discover_path(recent, 1).ends_with("&sort_by=first_air_date.desc&first_air_date.lte=2026-12-10")
        );
    }

    #[test]
    fn a_list_answer_reads_as_titles_and_its_page_count() {
        let body = serde_json::json!({"total_pages": 900, "results": [
            {"id": 1, "title": "Film", "release_date": "1999-10-15", "poster_path": "/f.jpg"},
            {"id": 2, "name": "Series", "first_air_date": "2026-01-02"},
            {"id": 3},
            {"title": "No id"}
        ]});
        let page = page_of(&body);
        assert_eq!(page.total_pages, PAGE_CAP, "TMDB serves no page past its cap");
        assert_eq!(
            page.titles,
            vec![
                Listed { tmdb: 1, title: "Film".into(), year: Some(1999), poster: Some("/f.jpg".into()) },
                Listed { tmdb: 2, title: "Series".into(), year: Some(2026), poster: None },
            ]
        );
    }

    /// A page is asked once for the rows' TTL, and a title's services once a day for every country and household.
    #[tokio::test]
    async fn pages_and_a_titles_services_are_asked_once() {
        let offers = HashMap::from([("UY".to_owned(), vec![8]), ("FI".to_owned(), vec![1899])]);
        let source = Arc::new(fake::Fake {
            trending: vec![vec![fake::listed(1, "A")]],
            offers: HashMap::from([(1, offers)]),
            ..fake::Fake::default()
        });
        let rows = Rows::new(source.clone(), Duration::from_secs(3600));
        for _ in 0..2 {
            assert_eq!(rows.trending(ObjectType::Movie, 1).await.unwrap().titles.len(), 1);
        }
        assert_eq!(rows.streams_on(ObjectType::Movie, 1, "uy", &[8, 337]).await, Ok(true));
        assert_eq!(rows.streams_on(ObjectType::Movie, 1, "FI", &[8]).await, Ok(false));
        assert_eq!(source.asked(), ["/trending/movie/week?page=1", "/movie/1/watch/providers"]);
    }

    #[test]
    fn a_providers_answer_reads_as_subscription_services_by_country() {
        let body = serde_json::json!({"results": {
            "UY": {"flatrate": [{"provider_id": 8}], "rent": [{"provider_id": 2}]},
            "FI": {"buy": [{"provider_id": 2}]}
        }});
        let offers = flatrate_of(&body);
        assert_eq!(offers["UY"], vec![8]);
        assert!(offers["FI"].is_empty(), "renting or buying is not streaming with a subscription");
    }
}
