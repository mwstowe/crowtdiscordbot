use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tracing::{error, info};

/// Results requested per search. We pick the best-matching one rather than
/// trusting Giphy's top hit, which is often unrelated for specific queries.
const RESULTS_PER_SEARCH: usize = 5;

/// The MST3K pool is small and searched by show or channel name plus a mood, so
/// look at more results per search before judging them.
const MST3K_RESULTS_PER_SEARCH: usize = 25;

/// Resolved queries remembered (including "no match"), so resolving the same
/// directive more than once doesn't repeat network requests.
const MEMO_CAPACITY: usize = 32;

/// Filler words ignored when judging whether a GIF matches a query.
const STOPWORDS: &[&str] = &[
    "a", "an", "the", "in", "on", "at", "of", "to", "and", "or", "for", "with", "by", "from", "is",
    "are", "it", "its", "this", "that", "his", "her", "their",
];

/// A search result with the text we can use to judge its relevance.
#[derive(Debug, Clone, PartialEq)]
struct GifCandidate {
    url: String,
    title: String,
    slug: String,
}

pub struct GiphyClient {
    api_key: String,
    http_client: reqwest::Client,
    /// query (lowercased) -> resolved URL, or None for "no relevant GIF"
    memo: Mutex<HashMap<String, Option<String>>>,
}

impl GiphyClient {
    pub fn new(api_key: String) -> Self {
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("Failed to create Giphy HTTP client");
        Self {
            api_key,
            http_client,
            memo: Mutex::new(HashMap::new()),
        }
    }

    /// Search Giphy for a GIF that actually matches the query.
    ///
    /// Each search term is tried in turn (the full query, then a keywords-only
    /// form). From each batch of results, a GIF is accepted only if its title
    /// matches enough of the *original* query's keywords. Returns `Ok(None)`
    /// when nothing relevant is found: a missing GIF is better than a random
    /// one, and callers can fall back to a text response.
    pub async fn search_gif(&self, query: &str) -> Result<Option<String>> {
        self.search_gif_matching(query, Match::Strict).await
    }

    async fn search_gif_matching(&self, query: &str, mode: Match) -> Result<Option<String>> {
        let pool = Pool::Regular(mode);
        self.lookup(
            memo_key(query, pool),
            &keywords(query),
            Self::search_terms(query),
            mode,
            RESULTS_PER_SEARCH,
        )
        .await
    }

    /// Search for an MST3K-themed GIF matching a mood or reaction ("confused").
    ///
    /// Giphy has no MST3K channel, but a search for the show name finds its GIFs
    /// and RiffTrax (made by the MST3K cast, with the same old-movie footage)
    /// has an official channel searchable as `@rifftrax`. The mood is searched
    /// alongside each, and a GIF is accepted only if its *title* matches the
    /// mood, so the show name alone never makes something relevant.
    pub async fn search_mst3k_gif(&self, query: &str) -> Result<Option<String>> {
        let wanted = keywords(query);
        if wanted.is_empty() {
            return Ok(None);
        }
        self.lookup(
            memo_key(query, Pool::Mst3k),
            &wanted,
            mst3k_search_terms(&wanted),
            Match::Strict,
            MST3K_RESULTS_PER_SEARCH,
        )
        .await
    }

    /// Try each search term in turn and return the first relevant GIF.
    async fn lookup(
        &self,
        memo_key: String,
        wanted: &[String],
        terms: Vec<String>,
        mode: Match,
        limit: usize,
    ) -> Result<Option<String>> {
        if let Some(cached) = self.memo_get(&memo_key) {
            return Ok(cached);
        }

        let mut had_error = false;

        for term in terms {
            info!("Searching Giphy for GIF: {}", term);
            match self.fetch_candidates(&term, limit).await {
                Ok(candidates) => {
                    if let Some((candidate, matched)) = best_candidate(wanted, candidates, mode) {
                        info!(
                            "Found GIF for '{}' (matched {}/{} keywords, title: {:?}): {}",
                            term,
                            matched,
                            wanted.len(),
                            candidate.title,
                            candidate.url
                        );
                        self.memo_put(memo_key, Some(candidate.url.clone()));
                        return Ok(Some(candidate.url));
                    }
                    info!(
                        "No sufficiently relevant GIF among results for '{}' ({:?} match)",
                        term, mode
                    );
                }
                Err(e) => {
                    // Network/API error: log and try the next term.
                    had_error = true;
                    error!("Giphy search error for '{}': {:?}", term, e);
                }
            }
        }

        info!("No relevant GIF found for '{}'", wanted.join(" "));
        // Don't remember a miss that might just have been a transient failure.
        if !had_error {
            self.memo_put(memo_key, None);
        }
        Ok(None)
    }

    fn memo_get(&self, key: &str) -> Option<Option<String>> {
        let memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        memo.get(key).cloned()
    }

    fn memo_put(&self, key: String, value: Option<String>) {
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        if memo.len() >= MEMO_CAPACITY {
            memo.clear();
        }
        memo.insert(key, value);
    }

    /// Search terms to try, most specific first: the full query, then its
    /// keywords alone (filler words removed), then just the leading keywords
    /// for long queries. There is deliberately no generic or random fallback.
    fn search_terms(query: &str) -> Vec<String> {
        let cleaned = query.trim();
        let mut terms: Vec<String> = Vec::new();
        if !cleaned.is_empty() {
            terms.push(cleaned.to_string());
        }

        let kw = keywords(cleaned);
        let mut push_unique = |term: String| {
            if !terms.iter().any(|t| t.eq_ignore_ascii_case(&term)) {
                terms.push(term);
            }
        };
        if kw.len() >= 2 {
            push_unique(kw.join(" "));
        }
        if kw.len() > 3 {
            push_unique(kw[..3].join(" "));
        }
        terms
    }

    /// Fetch a batch of results for an exact query.
    async fn fetch_candidates(&self, query: &str, limit: usize) -> Result<Vec<GifCandidate>> {
        let url = format!(
            "https://api.giphy.com/v1/gifs/search?api_key={}&q={}&limit={}&rating=pg-13",
            self.api_key,
            urlencoding::encode(query),
            limit,
        );

        let response = self.http_client.get(&url).send().await?;
        let json: serde_json::Value = response.json().await?;
        Ok(parse_candidates(&json))
    }

    /// Check if a response is a GIF request (starts with "GIF:") and resolve it.
    /// Returns Some(gif_url) if it was a GIF request and we found one, None otherwise.
    pub async fn try_resolve_gif(&self, response: &str) -> Option<String> {
        let trimmed = response.trim();
        if !trimmed.starts_with("GIF:") {
            return None;
        }
        // Strip any number of leading "GIF:" prefixes (the model/multi-response
        // path occasionally double-wraps, e.g. "GIF: GIF: paper cutter").
        let search_term = strip_gif_prefixes(trimmed);
        if search_term.is_empty() {
            return None;
        }
        match self.search_gif(&search_term).await {
            Ok(Some(url)) => {
                info!("GIF resolved: {} -> {}", search_term, url);
                Some(url)
            }
            Ok(None) => {
                info!("No GIF found for: {}", search_term);
                None
            }
            Err(e) => {
                error!("Error searching for GIF: {:?}", e);
                None
            }
        }
    }

    /// Check if a response contains "GIF:" anywhere (even after text).
    /// Returns Some((text_before, gif_url)) if found and resolved, None otherwise.
    pub async fn try_resolve_embedded_gif(&self, response: &str) -> Option<(String, String)> {
        let trimmed = response.trim();
        if let Some(gif_pos) = trimmed.find("GIF:") {
            let text_before = trimmed[..gif_pos].trim().to_string();
            // Strip repeated "GIF:" prefixes from the remainder.
            let search_term = strip_gif_prefixes(&trimmed[gif_pos..]);
            if search_term.is_empty() {
                return None;
            }
            match self.search_gif(&search_term).await {
                Ok(Some(url)) => {
                    info!("Embedded GIF resolved: {} -> {}", search_term, url);
                    Some((text_before, url))
                }
                Ok(None) => None,
                Err(e) => {
                    error!("Error searching for embedded GIF: {:?}", e);
                    None
                }
            }
        } else {
            None
        }
    }

    /// Resolve one model option that may contain a GIF request, using `mode`.
    /// Returns `None` if it isn't a GIF request or no GIF matched.
    async fn resolve_option(&self, option: &str, pool: Pool) -> Option<GifReply> {
        let trimmed = option.trim();
        let (text, directive) = match trimmed.find("GIF:") {
            Some(pos) => (trimmed[..pos].trim(), &trimmed[pos..]),
            None => return None,
        };
        let search_term = strip_gif_prefixes(directive);
        if search_term.is_empty() {
            return None;
        }
        let found = match pool {
            Pool::Regular(mode) => self.search_gif_matching(&search_term, mode).await,
            Pool::Mst3k => self.search_mst3k_gif(&search_term).await,
        };
        match found {
            Ok(Some(url)) if text.is_empty() => {
                info!("GIF resolved ({:?}): {} -> {}", pool, search_term, url);
                Some(GifReply::Gif(url))
            }
            Ok(Some(url)) => {
                info!(
                    "Embedded GIF resolved ({:?}): {} -> {}",
                    pool, search_term, url
                );
                Some(GifReply::TextThenGif {
                    text: text.to_string(),
                    url,
                })
            }
            Ok(None) => None,
            Err(e) => {
                error!("Error searching for GIF '{}': {:?}", search_term, e);
                None
            }
        }
    }

    /// Decide what to send for the model's chosen response, which may ask for a
    /// GIF, given the other options it offered. Works down a ladder until
    /// something usable turns up:
    ///
    /// 1. the chosen GIF search, requiring most keywords in the GIF's title;
    /// 2. each of the model's other GIF searches, the same way;
    /// 3. an MST3K or RiffTrax GIF whose title matches one of those searches;
    /// 4. a plain-text option from the model;
    /// 5. if `relaxed`, the GIF searches again accepting any one-keyword title match.
    ///
    /// Steps 3 and 5 are for requests addressed to the bot, where something beats
    /// nothing; spontaneous interjections stop after step 2 and stay silent
    /// rather than guess. A response that doesn't ask for a GIF is returned as
    /// [`GifReply::Text`].
    pub async fn resolve_reply(
        &self,
        selected: &str,
        alternatives: &[String],
        relaxed: bool,
    ) -> GifReply {
        if !selected.contains("GIF:") {
            return GifReply::Text(selected.to_string());
        }

        // Every GIF the model suggested, the one it chose first.
        let mut options: Vec<&str> = vec![selected];
        for alt in alternatives {
            if alt.contains("GIF:") && !options.contains(&alt.as_str()) {
                options.push(alt);
            }
        }

        for option in &options {
            if let Some(reply) = self
                .resolve_option(option, Pool::Regular(Match::Strict))
                .await
            {
                return reply;
            }
        }
        if relaxed {
            for option in &options {
                if let Some(reply) = self.resolve_option(option, Pool::Mst3k).await {
                    return reply;
                }
            }
        }
        if let Some(text) = alternatives
            .iter()
            .find(|alt| !alt.contains("GIF:") && !alt.trim().is_empty())
        {
            info!("No relevant GIF for any option; using a text alternative instead");
            return GifReply::Text(text.clone());
        }
        if relaxed {
            for option in &options {
                if let Some(reply) = self
                    .resolve_option(option, Pool::Regular(Match::Relaxed))
                    .await
                {
                    return reply;
                }
            }
        }
        info!("No GIF or text alternative available for {:?}", selected);
        GifReply::Nothing
    }
}

/// What to send for a response that may have asked for a GIF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GifReply {
    /// Just this GIF.
    Gif(String),
    /// A line of text, then the GIF.
    TextThenGif { text: String, url: String },
    /// An ordinary text reply (no GIF was wanted, or none could be found).
    Text(String),
    /// Nothing usable. The raw "GIF:" marker must never be posted.
    Nothing,
}

/// Sent when someone asked the bot directly and no GIF could be found.
pub const NO_GIF_REPLY: &str =
    "I dug through the GIF archives and found nothing worth posting. Try different words?";

/// Where a GIF search looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pool {
    /// Giphy generally, matched as `Match` describes.
    Regular(Match),
    /// MST3K and RiffTrax GIFs only (see [`GiphyClient::search_mst3k_gif`]).
    Mst3k,
}

/// Memo key for a query. Strict regular lookups use the bare lowercased query.
fn memo_key(query: &str, pool: Pool) -> String {
    let key = query.trim().to_lowercase();
    match pool {
        Pool::Regular(Match::Strict) => key,
        Pool::Regular(Match::Relaxed) => format!("relaxed: {key}"),
        Pool::Mst3k => format!("mst3k: {key}"),
    }
}

/// Searches for a mood within the MST3K pool: the show name, then the RiffTrax
/// channel (`@rifftrax` limits a Giphy search to that channel).
fn mst3k_search_terms(wanted: &[String]) -> Vec<String> {
    let mood = wanted.join(" ");
    vec![format!("mst3k {mood}"), format!("@rifftrax {mood}")]
}

/// Lowercased alphanumeric words of a string.
fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect()
}

/// Significant words of a query: filler words removed, duplicates dropped,
/// original order kept.
fn keywords(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    tokenize(query)
        .into_iter()
        .filter(|w| w.len() >= 2 && !STOPWORDS.contains(&w.as_str()))
        .filter(|w| seen.insert(w.clone()))
        .collect()
}

/// Crude stemmer so "spinning" matches "spin" and "dancing" matches "dance".
/// Only needs to be consistent between query words and title words.
fn stem(word: &str) -> String {
    let word = word.to_lowercase();
    let mut base = word.as_str();
    let mut verb_suffix = false;
    for suffix in ["ing", "ed", "es", "s"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            if stripped.len() >= 3 {
                base = stripped;
                verb_suffix = suffix == "ing" || suffix == "ed";
                break;
            }
        }
    }
    let mut out = base.to_string();
    // Undouble a final consonant added before -ing/-ed: spinn -> spin
    if verb_suffix {
        let bytes = out.as_bytes();
        let n = bytes.len();
        if n >= 2 && bytes[n - 1] == bytes[n - 2] && b"bdgmnprt".contains(&bytes[n - 1]) {
            out.pop();
        }
    }
    // dance / dancing / dances -> danc
    if out.len() > 3 && out.ends_with('e') {
        out.pop();
    }
    out
}

/// How closely a GIF's title must match the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    /// Most of the request's keywords (see [`required_matches`]).
    Strict,
    /// Any one keyword. Giphy ranks by hidden tags, so a good reaction GIF
    /// often has a title that shares only a word or two with the request
    /// ("Tired Give Up GIF" for "throwing hands up").
    Relaxed,
}

/// How many keywords a GIF's title must match to count as relevant. Strict:
/// all of them for short queries, about half for longer ones. Relaxed: one.
fn required_matches(keyword_count: usize, mode: Match) -> usize {
    match mode {
        Match::Relaxed => keyword_count.min(1),
        Match::Strict if keyword_count <= 2 => keyword_count,
        Match::Strict => keyword_count.div_ceil(2),
    }
}

/// Number of query keywords found in a candidate's title or slug.
fn score(keyword_stems: &[String], candidate: &GifCandidate) -> usize {
    let words: HashSet<String> = tokenize(&candidate.title)
        .into_iter()
        .chain(tokenize(&candidate.slug))
        .map(|w| stem(&w))
        .collect();
    keyword_stems.iter().filter(|k| words.contains(*k)).count()
}

/// The most relevant candidate (ties go to Giphy's own ranking), or None if
/// none matches enough of the query's keywords.
fn best_candidate(
    wanted: &[String],
    candidates: Vec<GifCandidate>,
    mode: Match,
) -> Option<(GifCandidate, usize)> {
    let needed = required_matches(wanted.len(), mode);
    let wanted_stems: Vec<String> = wanted.iter().map(|w| stem(w)).collect();

    let mut best: Option<(GifCandidate, usize)> = None;
    for candidate in candidates {
        let matched = score(&wanted_stems, &candidate);
        if matched < needed {
            continue;
        }
        if best.as_ref().is_none_or(|(_, b)| matched > *b) {
            best = Some((candidate, matched));
        }
    }
    best
}

/// Pull candidates out of a Giphy search response. Prefers the downsized
/// rendition (smaller, embeds reliably) and falls back to the original.
fn parse_candidates(json: &serde_json::Value) -> Vec<GifCandidate> {
    let Some(items) = json.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let url = item
                .pointer("/images/downsized/url")
                .and_then(|u| u.as_str())
                .or_else(|| {
                    item.pointer("/images/original/url")
                        .and_then(|u| u.as_str())
                })?;
            Some(GifCandidate {
                url: url.to_string(),
                title: item
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                slug: item
                    .get("slug")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
            })
        })
        .collect()
}

/// Strip one or more leading "GIF:" prefixes (and surrounding whitespace) from a
/// string, returning the underlying search term. Handles the occasional
/// double-wrap like "GIF: GIF: paper cutter accident".
pub fn strip_gif_prefixes(s: &str) -> String {
    let mut cur = s.trim();
    while let Some(rest) = cur.strip_prefix("GIF:") {
        cur = rest.trim();
    }
    cur.to_string()
}

/// Returns true if the response is purely a GIF directive (starts with "GIF:").
pub fn is_gif_directive(response: &str) -> bool {
    response.trim().starts_with("GIF:")
}

/// The GIF instruction text to append to prompts
pub const GIF_INSTRUCTION: &str = r#"

GIF OPTION: If a reaction GIF would be funnier or more expressive than words, you may respond with ONLY "GIF: [search term]" where [search term] is a short phrase describing the perfect reaction GIF. Only use this when a GIF would genuinely be the best response. Example: "GIF: mind blown explosion""#;

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(title: &str) -> GifCandidate {
        GifCandidate {
            url: format!("https://media.giphy.com/{}.gif", title.replace(' ', "-")),
            title: title.to_string(),
            slug: title.to_lowercase().replace(' ', "-"),
        }
    }

    #[test]
    fn strips_single_and_double_gif_prefixes() {
        assert_eq!(
            strip_gif_prefixes("GIF: paper cutter accident"),
            "paper cutter accident"
        );
        // The occasional double-wrap must collapse to the real search term
        assert_eq!(
            strip_gif_prefixes("GIF: GIF: glowing angel chorus"),
            "glowing angel chorus"
        );
        assert_eq!(strip_gif_prefixes("  GIF:   shrug  "), "shrug");
    }

    #[test]
    fn detects_gif_directive() {
        assert!(is_gif_directive("GIF: mind blown"));
        assert!(is_gif_directive("  GIF: tumbleweed"));
        assert!(!is_gif_directive("That was wild. GIF: mind blown"));
        assert!(!is_gif_directive("just a normal sentence"));
    }

    #[test]
    fn keywords_drop_filler_and_duplicates() {
        assert_eq!(
            keywords("Sandra Bullock spinning in space"),
            vec!["sandra", "bullock", "spinning", "space"]
        );
        assert_eq!(keywords("the the cat and the cat"), vec!["cat"]);
        assert!(keywords("in the").is_empty());
    }

    #[test]
    fn stemming_unifies_common_word_forms() {
        assert_eq!(stem("spinning"), stem("spin"));
        assert_eq!(stem("dancing"), stem("dance"));
        assert_eq!(stem("dances"), stem("dance"));
        assert_eq!(stem("falling"), stem("fall"));
        assert_eq!(stem("hugged"), stem("hug"));
        assert_ne!(stem("space"), stem("spin"));
    }

    #[test]
    fn required_matches_scales_with_query_length() {
        let strict = |n| required_matches(n, Match::Strict);
        assert_eq!(strict(0), 0);
        assert_eq!(strict(1), 1);
        assert_eq!(strict(2), 2);
        assert_eq!(strict(3), 2);
        assert_eq!(strict(4), 2);
        assert_eq!(strict(5), 3);
        // Relaxed needs a single keyword however long the query is.
        assert_eq!(required_matches(0, Match::Relaxed), 0);
        assert_eq!(required_matches(1, Match::Relaxed), 1);
        assert_eq!(required_matches(6, Match::Relaxed), 1);
    }

    #[test]
    fn search_terms_have_no_generic_or_random_fallback() {
        let terms = GiphyClient::search_terms("Sandra Bullock spinning in space");
        assert_eq!(
            terms,
            vec![
                "Sandra Bullock spinning in space",
                "sandra bullock spinning space",
                "sandra bullock spinning",
            ]
        );
        assert!(!terms.iter().any(|t| t == "shrug"));

        // A short query is just itself.
        assert_eq!(GiphyClient::search_terms("shrug"), vec!["shrug"]);
    }

    #[test]
    fn rejects_irrelevant_top_result() {
        // Giphy's top hit for a specific query is often unrelated; it must not
        // be accepted just for ranking first.
        let wanted = keywords("Sandra Bullock spinning in space");
        let results = vec![candidate("Cat Dancing GIF"), candidate("Mind Blown GIF")];
        assert!(best_candidate(&wanted, results, Match::Strict).is_none());
    }

    #[test]
    fn picks_the_most_relevant_result_not_the_first() {
        let wanted = keywords("Sandra Bullock spinning in space");
        let results = vec![
            candidate("Space Cat GIF"),
            candidate("Sandra Bullock GIF"),
            candidate("Sandra Bullock Spinning In Space GIF"),
        ];
        let (best, matched) = best_candidate(&wanted, results, Match::Strict).unwrap();
        assert_eq!(best.title, "Sandra Bullock Spinning In Space GIF");
        assert_eq!(matched, 4);
    }

    #[test]
    fn ties_go_to_giphys_own_ranking() {
        let wanted = keywords("mind blown");
        let results = vec![candidate("Mind Blown GIF"), candidate("Blown Mind Wow GIF")];
        let (best, _) = best_candidate(&wanted, results, Match::Strict).unwrap();
        assert_eq!(best.title, "Mind Blown GIF");
    }

    #[test]
    fn short_queries_require_every_keyword() {
        let wanted = keywords("mind blown");
        assert!(
            best_candidate(&wanted, vec![candidate("Blown Away GIF")], Match::Strict).is_none()
        );
    }

    #[test]
    fn parses_candidates_and_skips_entries_without_images() {
        let json = serde_json::json!({
            "data": [
                {"title": "A GIF", "slug": "a-gif",
                 "images": {"downsized": {"url": "https://x/d.gif"}, "original": {"url": "https://x/o.gif"}}},
                {"title": "Only original", "slug": "only-original",
                 "images": {"original": {"url": "https://x/o2.gif"}}},
                {"title": "No images", "slug": "none"}
            ]
        });
        let parsed = parse_candidates(&json);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].url, "https://x/d.gif");
        assert_eq!(parsed[1].url, "https://x/o2.gif");
        assert!(parse_candidates(&serde_json::json!({"meta": {}})).is_empty());
    }

    /// A client whose lookups are all answered from the memo (no network).
    fn offline_client(known: &[(&str, Pool, Option<&str>)]) -> GiphyClient {
        let client = GiphyClient::new("test-key".to_string());
        for (query, pool, url) in known {
            client.memo_put(memo_key(query, *pool), url.map(String::from));
        }
        client
    }

    const STRICT: Pool = Pool::Regular(Match::Strict);
    const RELAXED: Pool = Pool::Regular(Match::Relaxed);
    const URL_A: &str = "https://media.giphy.com/a.gif";
    const URL_B: &str = "https://media.giphy.com/b.gif";

    #[tokio::test]
    async fn non_gif_responses_pass_through_untouched() {
        let client = offline_client(&[]);
        let reply = client
            .resolve_reply("Just a text reply", &["other".to_string()], true)
            .await;
        assert_eq!(reply, GifReply::Text("Just a text reply".into()));
    }

    #[tokio::test]
    async fn a_resolvable_gif_is_sent_as_is() {
        let client = offline_client(&[("mind blown", STRICT, Some(URL_A))]);
        let reply = client
            .resolve_reply("GIF: mind blown", &["A text reply".to_string()], true)
            .await;
        assert_eq!(reply, GifReply::Gif(URL_A.into()));
    }

    #[tokio::test]
    async fn another_gif_option_rescues_an_unresolvable_choice() {
        // The reported failure: the chosen search found nothing, but the model's
        // other GIF options were fine and used to be ignored.
        let client = offline_client(&[
            ("throwing hands up", STRICT, None),
            ("facepalm", STRICT, Some(URL_B)),
        ]);
        let options = vec![
            "GIF: confused blinking".to_string(),
            "GIF: throwing hands up".to_string(),
            "GIF: facepalm".to_string(),
        ];
        // "confused blinking" is tried first among the alternatives but also misses.
        let client = {
            client.memo_put(memo_key("confused blinking", STRICT), None);
            client
        };
        let reply = client
            .resolve_reply("GIF: throwing hands up", &options, false)
            .await;
        assert_eq!(reply, GifReply::Gif(URL_B.into()));
    }

    #[tokio::test]
    async fn text_alternative_beats_a_relaxed_gif() {
        let client = offline_client(&[
            ("sandra bullock", STRICT, None),
            ("sandra bullock", Pool::Mst3k, None),
            ("sandra bullock", RELAXED, Some(URL_A)),
        ]);
        let options = vec![
            "GIF: sandra bullock".to_string(),
            "A text reply".to_string(),
        ];
        let reply = client
            .resolve_reply("GIF: sandra bullock", &options, true)
            .await;
        assert_eq!(reply, GifReply::Text("A text reply".into()));
    }

    #[tokio::test]
    async fn relaxed_matching_is_the_last_resort_and_only_when_asked() {
        let client = offline_client(&[
            ("throwing hands up", STRICT, None),
            ("throwing hands up", Pool::Mst3k, None),
            ("throwing hands up", RELAXED, Some(URL_A)),
        ]);
        let options = vec!["GIF: throwing hands up".to_string()];
        let strict_only = client
            .resolve_reply("GIF: throwing hands up", &options, false)
            .await;
        assert_eq!(strict_only, GifReply::Nothing);
        let relaxed = client
            .resolve_reply("GIF: throwing hands up", &options, true)
            .await;
        assert_eq!(relaxed, GifReply::Gif(URL_A.into()));
    }

    #[tokio::test]
    async fn gif_text_embedded_in_a_reply_is_split_out() {
        let client = offline_client(&[("facepalm", STRICT, Some(URL_A))]);
        let reply = client
            .resolve_reply("Well, that happened. GIF: facepalm", &[], false)
            .await;
        assert_eq!(
            reply,
            GifReply::TextThenGif {
                text: "Well, that happened.".into(),
                url: URL_A.into()
            }
        );
    }

    #[tokio::test]
    async fn nothing_usable_never_leaks_the_raw_marker() {
        let client = offline_client(&[
            ("nothing matches", STRICT, None),
            ("nothing matches", Pool::Mst3k, None),
            ("nothing matches", RELAXED, None),
        ]);
        for relaxed in [false, true] {
            let reply = client
                .resolve_reply("GIF: nothing matches", &[], relaxed)
                .await;
            assert_eq!(reply, GifReply::Nothing);
        }
        // An empty search term is nothing to look up, not an error.
        let reply = client.resolve_reply("GIF:", &[], true).await;
        assert_eq!(reply, GifReply::Nothing);
    }

    #[test]
    fn relaxed_accepts_a_one_word_title_match_that_strict_rejects() {
        // Real Giphy results for "throwing hands up": good reactions whose
        // titles share only a word with the request.
        let wanted = keywords("throwing hands up");
        let results = || {
            vec![
                candidate("Fox Tv What GIF by Paradise Hotel"),
                candidate("Oh Come On Season 2 GIF by The Office"),
                candidate("Tired Give Up GIF by Bounce"),
            ]
        };
        assert!(best_candidate(&wanted, results(), Match::Strict).is_none());
        let (best, matched) = best_candidate(&wanted, results(), Match::Relaxed).unwrap();
        assert_eq!(
            (best.title.as_str(), matched),
            ("Tired Give Up GIF by Bounce", 1)
        );
    }

    #[test]
    fn relaxed_still_rejects_results_that_share_nothing() {
        let wanted = keywords("Sandra Bullock spinning in space");
        let results = vec![candidate("Cat Dancing GIF"), candidate("Mind Blown GIF")];
        assert!(best_candidate(&wanted, results, Match::Relaxed).is_none());
    }

    #[test]
    fn strict_and_relaxed_lookups_are_remembered_separately() {
        assert_eq!(memo_key("  Facepalm ", STRICT), "facepalm");
        assert_ne!(memo_key("facepalm", STRICT), memo_key("facepalm", RELAXED));
        assert_ne!(
            memo_key("facepalm", STRICT),
            memo_key("facepalm", Pool::Mst3k)
        );
    }

    #[tokio::test]
    async fn mst3k_gif_is_used_after_the_regular_search_fails() {
        let client = offline_client(&[
            ("confused blinking", STRICT, None),
            ("confused blinking", Pool::Mst3k, Some(URL_B)),
        ]);
        let options = vec![
            "GIF: confused blinking".to_string(),
            "A text reply".to_string(),
        ];
        // For a direct request it beats the text alternative...
        let reply = client
            .resolve_reply("GIF: confused blinking", &options, true)
            .await;
        assert_eq!(reply, GifReply::Gif(URL_B.into()));
        // ...but spontaneous interjections never use it.
        let reply = client
            .resolve_reply("GIF: confused blinking", &options, false)
            .await;
        assert_eq!(reply, GifReply::Text("A text reply".into()));
    }

    #[tokio::test]
    async fn a_regular_match_beats_the_mst3k_pool() {
        // The MST3K lookup isn't seeded, so consulting it would hit the network.
        let client = offline_client(&[("facepalm", STRICT, Some(URL_A))]);
        let reply = client.resolve_reply("GIF: facepalm", &[], true).await;
        assert_eq!(reply, GifReply::Gif(URL_A.into()));
    }

    #[tokio::test]
    async fn mst3k_pool_is_tried_for_every_option_before_text() {
        let client = offline_client(&[
            ("sandra bullock", STRICT, None),
            ("sandra bullock", Pool::Mst3k, None),
            ("awkward", STRICT, None),
            ("awkward", Pool::Mst3k, Some(URL_B)),
        ]);
        let options = vec![
            "GIF: sandra bullock".to_string(),
            "GIF: awkward".to_string(),
            "A text reply".to_string(),
        ];
        let reply = client
            .resolve_reply("GIF: sandra bullock", &options, true)
            .await;
        assert_eq!(reply, GifReply::Gif(URL_B.into()));
    }

    #[test]
    fn mst3k_searches_pair_the_mood_with_the_show_and_the_riffs_channel() {
        let wanted = keywords("really confused look");
        assert_eq!(
            mst3k_search_terms(&wanted),
            vec![
                "mst3k really confused look",
                "@rifftrax really confused look"
            ]
        );
    }

    #[test]
    fn mst3k_results_must_match_the_mood_not_just_the_show() {
        // Real Giphy results. "mst3k confused" mostly returns MST3K-pool GIFs
        // about something else; only a title that mentions the mood qualifies.
        let wanted = keywords("confused");
        let from_show = vec![
            candidate("dance dancing GIF by RiffTrax"),
            candidate("A Talking Cat What GIF by RiffTrax"),
            candidate("Mystery Science Theater 3000 What GIF by RiffTrax"),
        ];
        assert!(best_candidate(&wanted, from_show, Match::Strict).is_none());
        let from_channel = vec![
            candidate("Yor Omg GIF by RiffTrax"),
            candidate("Sad Oh No GIF by RiffTrax"),
            candidate("Confused No Way GIF by RiffTrax"),
        ];
        let (best, _) = best_candidate(&wanted, from_channel, Match::Strict).unwrap();
        assert_eq!(best.title, "Confused No Way GIF by RiffTrax");
    }

    #[tokio::test]
    async fn mst3k_search_needs_a_mood_to_look_for() {
        let client = offline_client(&[]);
        // Only filler words: nothing to match against, and no network call.
        assert_eq!(client.search_mst3k_gif("the").await.unwrap(), None);
        assert_eq!(client.search_mst3k_gif("   ").await.unwrap(), None);
    }
}
