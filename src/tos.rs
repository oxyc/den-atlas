//! Fail-closed guard at the HTTP serving boundary. Dataset publication already rejects expressive prose fields;
//! this catches a future dynamic route (especially an MCP/TMDB hydration path) before the response leaves atlas.
//!
//! `verify_file` used to sit beside it, auditing the TMDB-derived metadata sidecar once at load because that
//! file went out verbatim under `trusted` and so never reached `guard_response`. Nothing is served verbatim
//! any more (#113): every TMDB-derived value atlas emits is built by a route and passes through
//! `guard_response` below, so the boundary check is the whole guard.
//!
//! What it audits is decided here and nowhere else: every response whose body is, or may be, JSON — whatever
//! `+json` name it goes by, or none — except on the two exact paths `exempt` names. A new route is guarded
//! by default and cannot opt out without changing `exempt` and the test that pins it.

use axum::body::{to_bytes, Body};
use axum::http::{header, StatusCode};
use axum::response::Response;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use std::collections::BTreeSet;
use std::fmt;

const MAX_DYNAMIC_JSON: usize = 2 * 1024 * 1024;
const PROHIBITED: &[&str] = &[
    "overview",
    "summary",
    "synopsis",
    "description",
    "plot",
    "plotsummary",
    "tagline",
    "storyline",
    "premise",
    "abstract",
    "blurb",
    "logline",
    "review",
];

/// Whether a key reads as a prose field once its case and every character but ASCII letters and digits are
/// dropped (`plot_summary`, `Over-view`). The longest prohibited name is 11 bytes, so a longer key cannot match
/// and the comparison needs no allocation.
fn is_prohibited(key: &str) -> bool {
    let mut name = [0u8; 12];
    let mut len = 0;
    for byte in key.bytes().filter(u8::is_ascii_alphanumeric) {
        if len == name.len() {
            return false;
        }
        name[len] = byte.to_ascii_lowercase();
        len += 1;
    }
    PROHIBITED.iter().any(|prohibited| prohibited.as_bytes() == &name[..len])
}

/// The guard as it was first written, over a parsed document: the reference `prohibited_keys` is held to.
#[cfg(test)]
fn normalized(key: &str) -> String {
    key.chars().filter(char::is_ascii_alphanumeric).flat_map(char::to_lowercase).collect()
}

#[cfg(test)]
fn walk(value: &serde_json::Value, found: &mut BTreeSet<String>) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, child) in object {
                if PROHIBITED.contains(&normalized(key).as_str()) {
                    found.insert(key.clone());
                }
                walk(child, found);
            }
        }
        serde_json::Value::Array(array) => array.iter().for_each(|child| walk(child, found)),
        _ => {}
    }
}

#[cfg(test)]
pub fn prohibited(value: &serde_json::Value) -> Vec<String> {
    let mut found = BTreeSet::new();
    walk(value, &mut found);
    found.into_iter().collect()
}

/// An object key, kept only when it is prohibited.
struct Key;

impl<'de> DeserializeSeed<'de> for Key {
    type Value = Option<String>;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for Key {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object key")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Self::Value, E> {
        Ok(is_prohibited(key).then(|| key.to_owned()))
    }
}

/// Reads one JSON value, parsing it as `serde_json::Value` would (the same grammar, number range and nesting
/// limit) but building nothing: the prohibited keys at any depth go into the set.
struct Scan<'a>(&'a mut BTreeSet<String>);

impl<'de> DeserializeSeed<'de> for Scan<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Scan<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(Scan(&mut *self.0))?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key_seed(Key)? {
            if let Some(key) = key {
                self.0.insert(key);
            }
            map.next_value_seed(Scan(&mut *self.0))?;
        }
        Ok(())
    }
}

/// The prohibited keys of a JSON document, at any depth, sorted. An error is what `serde_json::from_slice`
/// would say about the same bytes: the document is read once, as a whole, and not kept.
fn prohibited_keys(bytes: &[u8]) -> Result<Vec<String>, serde_json::Error> {
    let mut found = BTreeSet::new();
    let mut reader = serde_json::Deserializer::from_slice(bytes);
    Scan(&mut found).deserialize(&mut reader)?;
    reader.end()?;
    Ok(found.into_iter().collect())
}

/// The routes whose bodies are exempt, by exact path (the install config segment already removed). Both carry
/// atlas's own prose under a key the guard refuses — the Stremio manifest's `description` is required by that
/// protocol — and neither holds anything derived from TMDB. Exact paths, not prefixes, so no route can be hung
/// under an exemption by accident.
pub fn exempt(route: &str) -> bool {
    matches!(route, "/manifest.json" | "/dataset.json")
}

/// Whether a body is audited: any JSON media type (`application/json`, `text/json`, any `+json` suffix), and a
/// body whose type is absent or unreadable, since nothing then says it is not JSON.
fn audited(content_type: Option<&header::HeaderValue>) -> bool {
    let Some(Ok(content_type)) = content_type.map(|value| value.to_str()) else { return true };
    let essence = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    essence == "application/json" || essence == "text/json" || essence.ends_with("+json")
}

fn refused(detail: &str) -> Response {
    crate::util::json_response(
        serde_json::json!({ "error": "unsafe_response", "detail": detail }).to_string(),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
}

/// Inspect every response at the last common boundary. A future route cannot accidentally return a TMDB
/// overview merely because its author forgot to call a route-specific helper.
pub async fn guard_response(response: Response, exempt: bool) -> Response {
    if exempt || response.status() == StatusCode::NOT_MODIFIED {
        return response;
    }
    if !audited(response.headers().get(header::CONTENT_TYPE)) {
        return response;
    }
    // A byte range of a JSON body cannot be audited: the keys that would refuse it may lie outside the slice,
    // while the slice itself — a bare string value, say — still parses. The whole body is the only thing the
    // guard can judge, so a partial one is refused rather than passed.
    if response.status() == StatusCode::PARTIAL_CONTENT {
        eprintln!("serving guard refused a byte range of a JSON response");
        return refused("a byte range of a JSON response cannot be audited for prohibited prose");
    }
    let (parts, body) = response.into_parts();
    let bytes = match to_bytes(body, MAX_DYNAMIC_JSON).await {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("serving guard refused an oversized JSON response: {error}");
            return refused("response could not be audited for prohibited prose");
        }
    };
    if bytes.is_empty() {
        return Response::from_parts(parts, Body::empty());
    }
    let keys = match prohibited_keys(&bytes) {
        Ok(keys) => keys,
        Err(error) => {
            eprintln!("serving guard refused invalid JSON: {error}");
            return refused("response was not valid JSON");
        }
    };
    if !keys.is_empty() {
        eprintln!("serving guard refused prohibited prose field(s): {}", keys.join(", "));
        return refused("response contained prohibited prose fields");
    }
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn guarded(content_type: Option<&str>, status: StatusCode, body: &'static str) -> StatusCode {
        let mut response = Response::builder().status(status);
        if let Some(content_type) = content_type {
            response = response.header(header::CONTENT_TYPE, content_type);
        }
        guard_response(response.body(Body::from(body)).unwrap(), false).await.status()
    }

    #[test]
    fn prose_keys_are_caught_but_values_are_not() {
        let unsafe_value = serde_json::json!({"titles": [{"title": "X", "plotSummary": "text"}]});
        assert_eq!(prohibited(&unsafe_value), ["plotSummary"]);
        assert!(prohibited(&serde_json::json!({"title": "Overview", "label": "Plot"})).is_empty());
    }

    #[tokio::test]
    async fn the_final_response_boundary_refuses_prose() {
        let response = crate::util::json_response(r#"{"title":"X","overview":"TMDB prose"}"#, StatusCode::OK);
        let response = guard_response(response, false).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("unsafe_response"));
    }

    #[tokio::test]
    async fn an_exempt_route_passes_unread() {
        let response = crate::util::json_response(r#"{"description":"our manifest"}"#, StatusCode::OK);
        assert_eq!(guard_response(response, true).await.status(), StatusCode::OK);
    }

    /// The provider catalog and the title-search catalog live under `/catalog/`, and so would any route
    /// someone later hung beside them; an MCP route is guarded wherever it is mounted. Only the two exact
    /// paths whose own prose the guard would refuse are exempt.
    #[test]
    fn only_the_manifest_and_the_descriptor_are_exempt() {
        assert!(exempt("/manifest.json"));
        assert!(exempt("/dataset.json"));
        for route in [
            "/catalog/movie/jw-nfx.json",
            "/catalog/movie/den-titles/search=x.json",
            "/catalog/mcp.json",
            "/mcp",
            "/mcp/tools/call",
            "/index/query.json",
            "/index/schema.json",
            "/manifest.json/mcp",
            "/dataset.json/mcp",
            "/",
        ] {
            assert!(!exempt(route), "{route} escapes the prose guard");
        }
    }

    /// JSON under any of its names is JSON, and a body that names no type is audited rather than trusted.
    #[tokio::test]
    async fn json_by_any_name_is_audited() {
        let prose = r#"{"overview":"TMDB prose"}"#;
        for content_type in [
            Some("application/json"),
            Some("application/json; charset=utf-8"),
            Some("Application/JSON"),
            Some("application/problem+json"),
            Some("application/vnd.api+json"),
            Some("text/json"),
            None,
        ] {
            let status = guarded(content_type, StatusCode::OK, prose).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{content_type:?} passed prose");
        }
        assert_eq!(
            guarded(Some("text/html; charset=utf-8"), StatusCode::OK, "<p>x</p>").await,
            StatusCode::OK
        );
        assert_eq!(guarded(Some("text/plain"), StatusCode::OK, "den_up 1").await, StatusCode::OK);
    }

    /// What the guard said before it scanned bytes: parse the whole body into a `Value`, then walk it.
    fn reference(bytes: &[u8]) -> Option<Vec<String>> {
        serde_json::from_slice::<serde_json::Value>(bytes).ok().map(|value| prohibited(&value))
    }

    fn scanned(bytes: &[u8]) -> Option<Vec<String>> {
        prohibited_keys(bytes).ok()
    }

    /// Every JSON file the repository carries: TMDB-shaped ones (TVmaze's `summary`) hold prohibited keys.
    fn fixtures() -> Vec<(&'static str, &'static str)> {
        macro_rules! fixture {
            ($path:literal) => {
                ($path, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/", $path)))
            };
        }
        vec![
            fixture!("tests/fixtures/facets-canonical.json"),
            fixture!("tests/fixtures/tvmaze/169.json"),
            fixture!("tests/fixtures/tvmaze/55350.json"),
            fixture!("tests/fixtures/tvmaze/78665.json"),
            fixture!("fixtures/billboard/animation.json"),
            fixture!("fixtures/billboard/comedy.json"),
            fixture!("fixtures/billboard/crime.json"),
            fixture!("fixtures/billboard/horror.json"),
            fixture!("fixtures/billboard/scifi.json"),
            fixture!("judged/billboard.json"),
            fixture!("judged/franchise.json"),
            fixture!("judged/queries.json"),
            fixture!("judged/rail-cross.json"),
            fixture!("judged/rail.json"),
            fixture!("src/similar-golden.json"),
        ]
    }

    #[test]
    fn scanning_bytes_gives_the_verdict_parsing_a_value_gave_on_every_fixture() {
        for (path, text) in fixtures() {
            assert_eq!(scanned(text.as_bytes()), reference(text.as_bytes()), "{path}");
            assert!(scanned(text.as_bytes()).is_some(), "{path} is valid JSON");
            // The same document with a prose key above it and beside it: refused, naming those keys.
            for wrapped in [format!(r#"{{"Over-view":{text}}}"#), format!(r#"[{text},{{"plot_summary":1}}]"#)]
            {
                let keys = scanned(wrapped.as_bytes()).expect("still valid JSON");
                assert_eq!(Some(keys.clone()), reference(wrapped.as_bytes()), "{path}");
                assert!(!keys.is_empty(), "{path} wrapped under a prose key passed");
            }
            // A document cut short, at stepped offsets, is invalid under both, and a whole one never is.
            let bytes = text.as_bytes();
            for end in (0..bytes.len()).step_by(bytes.len() / 64 + 1) {
                assert_eq!(scanned(&bytes[..end]), reference(&bytes[..end]), "{path} cut at {end}");
            }
        }
    }

    /// Spellings of keys the normalisation must read alike, and bodies serde_json refuses or reads oddly.
    #[test]
    fn scanning_bytes_gives_the_verdict_parsing_a_value_gave_on_edge_documents() {
        let deep = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let deep_key = format!("{}{{\"overview\":1}}{}", "[".repeat(100), "]".repeat(100));
        let documents = vec![
            r#"{"overview":"x"}"#.to_owned(),
            r#"{"Over-View":"x"}"#.to_owned(),
            r#"{"plot_summary":"x"}"#.to_owned(),
            r#"{"PLOTSUMMARY":"x"}"#.to_owned(),
            r#"{"overview":"x"}"#.to_owned(),
            r#"{"overéview":"x"}"#.to_owned(),
            r#"{"ovérview":"x"}"#.to_owned(),
            r#"{"overviews":"x","plots":"y","a":{"b":[{"Tagline":1}]}}"#.to_owned(),
            r#"{"plotsummaryx":1,"overview1":1,"o verview":1}"#.to_owned(),
            r#"{"abcdefghijklmnopqrstuvwxyz":1,"abcdefghijkl":1}"#.to_owned(),
            r#"{"title":"Overview","label":"Plot"}"#.to_owned(),
            r#"[{"a":1},{"review":[]}]"#.to_owned(),
            r#"  {"summary" : null }  "#.to_owned(),
            r#""overview""#.to_owned(),
            "42".to_owned(),
            "null".to_owned(),
            "[]".to_owned(),
            "{}".to_owned(),
            "1e999".to_owned(),
            r#"{"a":1e999}"#.to_owned(),
            r#"{"a":-1e999}"#.to_owned(),
            r#"[18446744073709551616,-9223372036854775809,1.5e300]"#.to_owned(),
            r#"{"a":1}{"overview":1}"#.to_owned(),
            r#"{"a":1} x"#.to_owned(),
            r#"{"a":1,}"#.to_owned(),
            r#"{"a" 1}"#.to_owned(),
            r#"{1:2}"#.to_owned(),
            r#"{"a":"\ud800"}"#.to_owned(),
            r#"{"\ud800":1}"#.to_owned(),
            "{\"a\":\"line\nbreak\"}".to_owned(),
            r#"{"a":tru}"#.to_owned(),
            r#"{"overview""#.to_owned(),
            String::new(),
            " ".to_owned(),
            deep(127),
            deep(128),
            deep(129),
            deep(1000),
            deep_key,
        ];
        for document in &documents {
            assert_eq!(scanned(document.as_bytes()), reference(document.as_bytes()), "{document:.80}");
        }
        assert_eq!(scanned(&[b'{', 0xff, b'}']), reference(&[b'{', 0xff, b'}']), "invalid UTF-8");
        assert_eq!(scanned(br#"{"a":"\xff"}"#), reference(br#"{"a":"\xff"}"#));
    }

    /// Documents built from random trees under tricky key spellings, compact and indented, are read as the
    /// parsed value is. Keys are unique within an object by construction.
    #[test]
    fn scanning_bytes_gives_the_verdict_parsing_a_value_gave_on_generated_documents() {
        const KEYS: &[&str] = &[
            "overview",
            "Overview",
            "OVERVIEW",
            "plot",
            "plot_summary",
            "Plot-Summary",
            "plotSummary",
            "summary",
            "tagline",
            "title",
            "plots",
            "id",
            "a",
            "ob\u{e9}rview",
            "over\u{e9}view",
            "over\\view",
            "re view",
            "x\"y",
        ];
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self, bound: usize) -> usize {
                self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((self.0 >> 33) as usize) % bound
            }
        }
        fn tree(rng: &mut Lcg, depth: usize) -> serde_json::Value {
            match if depth == 0 { rng.next(4) } else { rng.next(7) } {
                0 => serde_json::Value::Null,
                1 => serde_json::json!(rng.next(1000) as f64 / 8.0),
                2 => serde_json::json!(rng.next(2) == 0),
                3 => serde_json::json!(KEYS[rng.next(KEYS.len())]),
                4 | 5 => {
                    let mut object = serde_json::Map::new();
                    for _ in 0..rng.next(5) {
                        object.insert(KEYS[rng.next(KEYS.len())].to_owned(), tree(rng, depth - 1));
                    }
                    serde_json::Value::Object(object)
                }
                _ => serde_json::Value::Array((0..rng.next(4)).map(|_| tree(rng, depth - 1)).collect()),
            }
        }
        let mut rng = Lcg(7);
        let mut refused = 0;
        for _ in 0..2000 {
            let value = tree(&mut rng, 5);
            for text in [value.to_string(), serde_json::to_string_pretty(&value).unwrap()] {
                let expected = reference(text.as_bytes());
                assert_eq!(scanned(text.as_bytes()), expected, "{text}");
                refused += usize::from(expected.is_some_and(|keys| !keys.is_empty()));
            }
        }
        assert!(refused > 500, "the generator reaches prohibited keys often enough to mean something");
    }

    /// The one place the two differ, and the safe side of it: a key repeated in an object keeps only its last
    /// value in a parsed document, so prose under the first copy used to go unseen.
    #[test]
    fn a_repeated_key_is_scanned_in_every_copy() {
        let body = br#"{"a":{"overview":"x"},"a":1}"#;
        assert_eq!(reference(body), Some(vec![]));
        assert_eq!(scanned(body), Some(vec!["overview".to_owned()]));
    }

    /// `Range: bytes=…` on a JSON route slices the body before the guard sees it. The slice of a refused
    /// body can be a bare string that parses cleanly and holds exactly the prose the whole was refused for.
    #[tokio::test]
    async fn a_byte_range_of_json_is_refused() {
        let slice = r#""the value of a prohibited key""#;
        let status = guarded(Some("application/json"), StatusCode::PARTIAL_CONTENT, slice).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(guarded(Some("application/json"), StatusCode::OK, slice).await, StatusCode::OK);
    }
}
