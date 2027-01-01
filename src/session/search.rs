//! Search over recorded [`Exchange`]s, as typed into the session list.
//!
//! A plain search holds words that must all appear, in any case, somewhere in the
//! exchange. `tag:`, `host:`, `method:` and `status:` look in one place only. A
//! regex search tries one expression on the same places.

use std::borrow::Cow;

use regex::{Regex, RegexBuilder};

use super::{Exchange, SessionSource};
use crate::middleware::HeaderMap;

pub enum Search {
    Words(Vec<SearchTerm>),
    Regex(Regex),
}

impl Search {
    /// Fails with the reason if `query` is not a valid regex.
    pub fn parse(query: &str, regex: bool) -> Result<Self, String> {
        let query = query.trim();
        if !regex || query.is_empty() {
            return Ok(Self::Words(parse_search_query(query)));
        }
        let regex = RegexBuilder::new(query).case_insensitive(true).build();
        regex.map(Self::Regex).map_err(|error| error.to_string())
    }

    pub fn matches(&self, ex: &Exchange) -> bool {
        match self {
            Self::Words(terms) => terms.iter().all(|term| term.matches(ex)),
            Self::Regex(regex) => any_text(ex, |text| regex.is_match(text)),
        }
    }
}

pub enum SearchTerm {
    Tag(String),
    Host(String),
    Method(String),
    /// A status such as `404`, a class such as `4xx`, or `pending`.
    Status(String),
    Text(String),
}

impl SearchTerm {
    pub fn matches(&self, ex: &Exchange) -> bool {
        match self {
            Self::Tag(tag) => labels(ex).any(|label| label.to_lowercase().contains(tag)),
            Self::Host(host) => ex.request.host.to_lowercase().contains(host),
            Self::Method(method) => ex.shown_method().to_lowercase().starts_with(method),
            Self::Status(wanted) => {
                let status = shown_status(ex);
                let fits = |(status, wanted)| status == wanted || wanted == 'x';
                wanted.len() <= status.len() && status.chars().zip(wanted.chars()).all(fits)
            }
            Self::Text(text) => any_text(ex, |found| found.to_lowercase().contains(text)),
        }
    }
}

/// Tries `matches` on everything the exchange holds, starting with what the list
/// shows: one line such as `GET https://api.test/users 404 HTTP/2 mitm`.
fn any_text(ex: &Exchange, matches: impl Fn(&str) -> bool) -> bool {
    let labels: Vec<_> = labels(ex).collect();
    let (method, uri, status) = (ex.shown_method(), &ex.request.uri, shown_status(ex));
    let line = format!("{method} {uri} {status} {}", labels.join(" "));
    let in_headers = |headers: &HeaderMap| {
        let mut headers = headers.iter();
        headers.any(|(name, value)| matches(&format!("{name}: {value}")))
    };
    matches(&line)
        || matches(&ex.request.host)
        || ex.note.as_deref().is_some_and(&matches)
        || ex
            .ws_frames
            .iter()
            .any(|frame| frame.payload_text.as_deref().is_some_and(&matches))
        || in_headers(&ex.request.headers)
        || ex.response.as_ref().is_some_and(|r| in_headers(&r.headers) || in_headers(&r.trailers))
        // Bodies come last, as they can take long to decode.
        || matches(&ex.request.body_text())
        || ex.response.as_ref().is_some_and(|r| matches(&r.body_text()))
}

fn shown_status(ex: &Exchange) -> Cow<'static, str> {
    match &ex.response {
        Some(response) if response.status > 0 => response.status.to_string().into(),
        None if ex.source != SessionSource::Imported => "pending".into(),
        // It will not get a reply any more.
        _ => "—".into(),
    }
}

/// The tags of an exchange, and what the list shows like tags.
fn labels(ex: &Exchange) -> impl Iterator<Item = Cow<'_, str>> {
    let data = ex.inspector_data.as_ref();
    let shown = [
        data.and_then(|data| data.jwt.as_ref()).map(|_| "jwt"),
        data.and_then(|data| data.graphql.as_ref())
            .map(|_| "graphql"),
    ];
    let protocols = [ex.app_label().into(), ex.wire_label().into()];
    let tags = ex.tags.iter().map(|tag| Cow::from(tag.as_str()));
    let shown = shown.into_iter().flatten().map(Cow::from);
    tags.chain(shown).chain(protocols)
}

pub fn parse_search_query(query: &str) -> Vec<SearchTerm> {
    let term = |word: &str| {
        let word = word.to_lowercase();
        let (field, value) = word.split_once(':').unwrap_or_default();
        let value = value.to_string();
        match field {
            "tag" => SearchTerm::Tag(value),
            "host" => SearchTerm::Host(value),
            "method" => SearchTerm::Method(value),
            "status" => SearchTerm::Status(value),
            _ => SearchTerm::Text(word),
        }
    };
    query.split_whitespace().map(term).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{RequestContext, ResponseContext};

    #[test]
    fn a_search_finds_what_the_list_shows() {
        let mut ex = Exchange {
            id: "a".into(),
            request: RequestContext {
                method: "PROPFIND".into(),
                uri: "https://api.test/users?id=7".into(),
                host: "api.test".into(),
                headers: [("x-trace".to_string(), "abc".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            response: Some(ResponseContext {
                status: 404,
                body: "Nothing Here".into(),
                trailers: [("x-checksum".to_string(), "def".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            tags: vec!["Replay".into(), "mitm".into()],
            ..Default::default()
        };
        let finds =
            |ex: &Exchange, query: &str, regex| Search::parse(query, regex).unwrap().matches(ex);
        for query in [
            "",
            "propfind",
            "404",
            "mitm",
            "replay",
            "X-Trace",
            "x-checksum: def",
            "nothing",
            "id=7",
            "status:",
            "status:404",
            "Status:4XX",
            "status:4",
            "METHOD:prop",
            "TAG:replay",
            "tag:mitm",
            "HOST:API",
            "propfind users 404",
        ] {
            assert!(finds(&ex, query, false), "{query}");
        }
        for query in [
            "status:5xx",
            "status:pending",
            "status:4040",
            "method:get",
            "tag:jwt",
            "404 500",
        ] {
            assert!(!finds(&ex, query, false), "{query}");
        }
        for query in ["^propfind .*users.* 404", "^x-trace: a.c$", "here$"] {
            assert!(finds(&ex, query, true), "{query}");
        }
        assert!(Search::parse("(", true).is_err());

        ex.note = Some("Ask Mia".into());
        assert!(finds(&ex, "mia", false));
        assert!(!finds(&ex, "tom", false));

        // Compose records this if no server answered.
        ex.response.as_mut().unwrap().status = 0;
        assert!(finds(&ex, "status:—", false));
        assert!(!finds(&ex, "status:0", false));

        ex.response = None;
        assert!(finds(&ex, "status:pending", false));
        assert!(!finds(&ex, "status:4xx", false));
        ex.source = SessionSource::Imported;
        assert!(!finds(&ex, "status:pending", false));

        // Not every https request was decrypted. Compose sends some, too.
        ex.tags.clear();
        assert!(!finds(&ex, "mitm", false));
    }
}
