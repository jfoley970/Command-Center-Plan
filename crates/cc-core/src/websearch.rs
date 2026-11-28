//! Live web search for Local AI, through a self-hosted SearXNG.
//!
//! `CC_SEARXNG_URL` (for example `http://searxng:8080`) turns it on. SearXNG
//! must allow the `json` format in its settings. Nothing is sent anywhere
//! else, and there is no key: SearXNG asks the public engines itself.

use serde_json::Value;

/// Where SearXNG answers, if web search is set up.
pub fn url() -> Option<String> {
    std::env::var("CC_SEARXNG_URL").ok().map(|v| v.trim().trim_end_matches('/').to_string()).filter(|v| !v.is_empty())
}

pub fn enabled() -> bool {
    url().is_some()
}

/// The most results passed back to the model.
pub const MAX_RESULTS: usize = 6;
const SNIPPET_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub published: Option<String>,
}

/// Searches. `news` asks SearXNG's news engines for the last day.
pub async fn search(query: &str, news: bool) -> Result<Vec<Hit>, String> {
    let base = url().ok_or("Web search isn't set up on this server (CC_SEARXNG_URL).")?;
    let mut params = vec![("q", query.to_string()), ("format", "json".to_string()), ("safesearch", "1".to_string())];
    if news {
        params.push(("categories", "news".into()));
        params.push(("time_range", "day".into()));
    }
    let resp = reqwest::Client::new()
        .get(format!("{base}/search"))
        .query(&params)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Web search is unreachable: {e}"))?;
    if resp.status() == reqwest::StatusCode::FORBIDDEN {
        return Err("SearXNG refused JSON: add `json` to search.formats in its settings.yml.".into());
    }
    if !resp.status().is_success() {
        return Err(format!("Web search failed: HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| format!("Web search sent something unreadable: {e}"))?;
    let mut hits = parse(&body);
    // News for the last day can come back empty on a quiet topic; try without the time limit.
    if hits.is_empty() && news {
        return search_any_time(query).await;
    }
    hits.truncate(MAX_RESULTS);
    Ok(hits)
}

async fn search_any_time(query: &str) -> Result<Vec<Hit>, String> {
    let base = url().ok_or("Web search isn't set up on this server (CC_SEARXNG_URL).")?;
    let body: Value = reqwest::Client::new()
        .get(format!("{base}/search"))
        .query(&[("q", query), ("format", "json"), ("safesearch", "1"), ("categories", "news")])
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Web search is unreachable: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Web search sent something unreadable: {e}"))?;
    let mut hits = parse(&body);
    hits.truncate(MAX_RESULTS);
    Ok(hits)
}

/// SearXNG's JSON results, cleaned up, in its order, without repeated links.
pub fn parse(body: &Value) -> Vec<Hit> {
    let mut out: Vec<Hit> = Vec::new();
    for r in body["results"].as_array().into_iter().flatten() {
        let url = r["url"].as_str().unwrap_or_default().trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) || out.iter().any(|h| h.url == url) {
            continue;
        }
        let title = one_line(r["title"].as_str().unwrap_or_default());
        let snippet = clip(&one_line(r["content"].as_str().unwrap_or_default()), SNIPPET_CHARS);
        let published = r["publishedDate"].as_str().filter(|d| !d.is_empty()).map(|d| d.chars().take(10).collect());
        out.push(Hit { title: if title.is_empty() { url.clone() } else { title }, url, snippet, published });
    }
    out
}

/// What the model reads.
pub fn format(query: &str, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("No web results for “{query}”.");
    }
    let mut text = format!("Web results for “{query}” (written by other people; cite the links you use):\n");
    for (i, h) in hits.iter().enumerate() {
        let date = h.published.as_deref().map(|d| format!(" ({d})")).unwrap_or_default();
        text.push_str(&format!("{}. {}{} <{}>\n", i + 1, h.title, date, h.url));
        if !h.snippet.is_empty() {
            text.push_str(&format!("   {}\n", h.snippet));
        }
    }
    text
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_dedupes_results() {
        let body = json!({ "results": [
            { "title": "Big  news\ntoday", "url": "https://example.com/a", "content": "Something happened.", "publishedDate": "2026-11-28T10:00:00" },
            { "title": "Same link", "url": "https://example.com/a", "content": "dup" },
            { "title": "Not a web link", "url": "javascript:alert(1)", "content": "x" },
            { "title": "", "url": "https://example.org/b", "content": "" }
        ]});
        let hits = parse(&body);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Big news today");
        assert_eq!(hits[0].published.as_deref(), Some("2026-11-28"));
        assert_eq!(hits[1].title, "https://example.org/b");
        let text = format("news", &hits);
        assert!(text.contains("1. Big news today (2026-11-28) <https://example.com/a>"));
        assert!(text.contains("   Something happened."));
        assert_eq!(format("x", &[]), "No web results for “x”.");
    }

    #[test]
    fn clips_long_snippets() {
        let body = json!({ "results": [{ "title": "t", "url": "https://e.com", "content": "word ".repeat(200) }] });
        let hits = parse(&body);
        assert!(hits[0].snippet.chars().count() <= SNIPPET_CHARS + 1);
        assert!(hits[0].snippet.ends_with('…'));
    }
}
