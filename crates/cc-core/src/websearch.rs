//! Web search for Local AI through SearXNG, the self-hosted metasearch that
//! Open WebUI uses too (~/open-webui on the server). No key: only cc-server
//! and Open WebUI reach it, and it asks the public engines on their behalf.

use std::time::Duration;

use serde_json::Value;

/// Where SearXNG answers. On the server Compose sets `CC_SEARXNG_URL` to the
/// `searxng` service; without it, SearXNG on this computer.
pub fn url() -> String {
    std::env::var("CC_SEARXNG_URL")
        .ok()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8080".into())
}

pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// When the engine dates the result (news mostly).
    pub date: Option<String>,
}

/// Searches the web. `news` asks SearXNG's news engines instead of general ones.
pub async fn search(query: &str, news: bool, limit: usize) -> Result<Vec<Hit>, String> {
    let mut params = vec![("q", query), ("format", "json"), ("safesearch", "1")];
    if news {
        params.push(("categories", "news"));
    }
    let resp = reqwest::Client::new()
        .get(format!("{}/search", url()))
        .query(&params)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Could not reach web search (SearXNG) at {}: {e}", url()))?;
    if !resp.status().is_success() {
        return Err(format!("Web search (SearXNG) answered {}.", resp.status()));
    }
    let v: Value = resp.json().await.map_err(|e| format!("Web search sent something unreadable: {e}"))?;
    Ok(hits(&v, limit))
}

/// The results in SearXNG's JSON, best first, without repeats of one address.
fn hits(v: &Value, limit: usize) -> Vec<Hit> {
    let mut out: Vec<Hit> = vec![];
    for r in v["results"].as_array().into_iter().flatten() {
        let url = r["url"].as_str().unwrap_or_default().trim().to_string();
        if url.is_empty() || out.iter().any(|h| h.url == url) {
            continue;
        }
        let text = |k: &str| r[k].as_str().map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
        out.push(Hit {
            title: text("title"),
            url,
            snippet: text("content"),
            date: r["publishedDate"].as_str().filter(|d| !d.is_empty()).map(|d| d.chars().take(10).collect()),
        });
        if out.len() == limit {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_searxng_results() {
        let v = json!({ "results": [
            { "title": "Snow  in\nVail", "url": "https://a.example/1", "content": "Two feet overnight.", "publishedDate": "2026-11-28T06:00:00" },
            { "title": "Same page again", "url": "https://a.example/1", "content": "" },
            { "title": "No address" },
            { "title": "Second", "url": "https://b.example/", "content": "More.", "publishedDate": null },
            { "title": "Third", "url": "https://c.example/" }
        ]});
        let h = hits(&v, 2);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].title, "Snow in Vail");
        assert_eq!(h[0].date.as_deref(), Some("2026-11-28"));
        assert_eq!(h[1].url, "https://b.example/");
        assert!(h[1].date.is_none());
        assert!(hits(&json!({}), 5).is_empty());
    }
}
