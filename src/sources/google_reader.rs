use std::collections::HashSet;

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde_json::Value;

use crate::error::{AppError, Result};
use crate::http::send_with_retry;

use super::html::{html_to_text, truncate_chars};
use super::{FetchOptions, USER_AGENT};

const READ_STATE_TAG: &str = "user/-/state/com.google/read";

#[derive(Debug, Clone)]
pub struct GoogleReaderParams {
    pub base_url: String,
    pub username: String,
    pub api_password: String,
    pub stream: String,
    pub unread_only: bool,
    pub since_hours: Option<u64>,
    pub limit: usize,
    pub mark_as_read: bool,
}

#[derive(Debug, Clone)]
pub struct MarkReadBatch {
    pub base_url: String,
    pub auth_token: String,
    pub item_ids: Vec<String>,
}

pub struct GoogleReaderFetchResult {
    pub content: String,
    pub new_item_ids: Vec<String>,
    pub mark_read: Option<MarkReadBatch>,
}

/// Resolve user-friendly YAML stream shorthands into a Google Reader API stream path.
///
/// Supported shorthands:
/// - `"all"` / `"reading-list"` -> `user/-/state/com.google/reading-list`
/// - `"starred"` -> `user/-/state/com.google/starred`
/// - `"category:<name>"` / `"label:<name>"` -> `user/-/label/<percent-encoded name>`
/// - `"feed:<url>"` -> `feed/<percent-encoded url>`
/// - Raw `"user/..."` or `"feed/..."` -> passed through verbatim
pub fn resolve_stream_path(stream: &str) -> String {
    let trimmed = stream.trim();
    match trimmed {
        "" | "all" | "reading-list" => "user/-/state/com.google/reading-list".to_string(),
        "starred" => "user/-/state/com.google/starred".to_string(),
        _ => {
            if let Some(name) = trimmed
                .strip_prefix("category:")
                .or_else(|| trimmed.strip_prefix("label:"))
            {
                format!("user/-/label/{}", percent_encode_segment(name.trim()))
            } else if let Some(feed_url) = trimmed.strip_prefix("feed:") {
                format!("feed/{}", percent_encode_segment(feed_url.trim()))
            } else if trimmed.starts_with("user/") || trimmed.starts_with("feed/") {
                trimmed.to_string()
            } else {
                // Treat bare names as a category/label for convenience
                format!("user/-/label/{}", percent_encode_segment(trimmed))
            }
        }
    }
}

/// Build a stable synthetic source key for `seen_source_items` scoped to this reader + stream.
pub fn seen_source_key(base_url: &str, stream: &str) -> String {
    format!(
        "greader:{}/{}",
        base_url.trim_end_matches('/'),
        resolve_stream_path(stream)
    )
}

pub async fn fetch(
    client: &Client,
    params: &GoogleReaderParams,
    seen_keys: Option<&HashSet<String>>,
    options: FetchOptions,
) -> Result<GoogleReaderFetchResult> {
    let base = params.base_url.trim_end_matches('/');
    let auth_token = client_login(
        client,
        base,
        &params.username,
        &params.api_password,
        options,
    )
    .await?;

    let stream_path = resolve_stream_path(&params.stream);
    let endpoint = format!("{base}/reader/api/0/stream/contents/{stream_path}");

    // When filtering against seen items, ask the server for extra items so we can still fill `limit`.
    let request_count = if seen_keys.is_some_and(|s| !s.is_empty()) {
        params
            .limit
            .saturating_mul(2)
            .max(params.limit.saturating_add(20))
            .min(200)
    } else {
        params.limit
    };

    let mut query: Vec<(&str, String)> = vec![
        ("output", "json".to_string()),
        ("n", request_count.to_string()),
    ];
    if params.unread_only {
        query.push(("xt", READ_STATE_TAG.to_string()));
    }
    if let Some(hours) = params.since_hours {
        let cutoff = Utc::now().timestamp() - (hours as i64).saturating_mul(3600);
        query.push(("ot", cutoff.to_string()));
    }

    let auth_header = format!("GoogleLogin auth={auth_token}");
    let resp = send_with_retry(&endpoint, options.retry, || {
        client
            .get(&endpoint)
            .timeout(options.timeout)
            .header("User-Agent", USER_AGENT)
            .header("Authorization", &auth_header)
            .query(&query)
    })
    .await
    .map_err(|e| AppError::Fetch {
        url: endpoint.clone(),
        message: e.to_string(),
    })?;

    let status = resp.status();
    let body = resp.text().await.map_err(|e| AppError::Fetch {
        url: endpoint.clone(),
        message: e.to_string(),
    })?;
    if !status.is_success() {
        return Err(AppError::Fetch {
            url: endpoint,
            message: format!("HTTP {status}: {}", truncate_chars(body.trim(), 300)),
        });
    }

    let payload: Value = serde_json::from_str(&body).map_err(|e| AppError::Fetch {
        url: endpoint.clone(),
        message: format!("invalid JSON from Google Reader stream: {e}"),
    })?;

    let (content, new_item_ids) = parse_stream_contents(&payload, params.limit, seen_keys);
    let mark_read = if params.mark_as_read && !new_item_ids.is_empty() {
        Some(MarkReadBatch {
            base_url: base.to_string(),
            auth_token,
            item_ids: new_item_ids.clone(),
        })
    } else {
        None
    };

    Ok(GoogleReaderFetchResult {
        content,
        new_item_ids,
        mark_read,
    })
}

/// Mark a batch of Google Reader item IDs as read via `/reader/api/0/token` + `/reader/api/0/edit-tag`.
pub async fn mark_items_read(
    client: &Client,
    batch: &MarkReadBatch,
    options: FetchOptions,
) -> Result<()> {
    if batch.item_ids.is_empty() {
        return Ok(());
    }

    let base = batch.base_url.trim_end_matches('/');
    let auth_header = format!("GoogleLogin auth={}", batch.auth_token);

    let token_url = format!("{base}/reader/api/0/token");
    let token_resp = send_with_retry(&token_url, options.retry, || {
        client
            .get(&token_url)
            .timeout(options.timeout)
            .header("User-Agent", USER_AGENT)
            .header("Authorization", &auth_header)
    })
    .await
    .map_err(|e| AppError::Fetch {
        url: token_url.clone(),
        message: e.to_string(),
    })?;
    let token_status = token_resp.status();
    let action_token = token_resp
        .text()
        .await
        .map_err(|e| AppError::Fetch {
            url: token_url.clone(),
            message: e.to_string(),
        })?
        .trim()
        .to_string();
    if !token_status.is_success() || action_token.is_empty() {
        return Err(AppError::Fetch {
            url: token_url,
            message: format!("failed to obtain edit token (HTTP {token_status})"),
        });
    }

    let edit_url = format!("{base}/reader/api/0/edit-tag");
    let mut form: Vec<(&str, String)> = Vec::with_capacity(batch.item_ids.len() + 2);
    form.push(("a", READ_STATE_TAG.to_string()));
    form.push(("T", action_token));
    for id in &batch.item_ids {
        form.push(("i", id.clone()));
    }

    let resp = send_with_retry(&edit_url, options.retry, || {
        client
            .post(&edit_url)
            .timeout(options.timeout)
            .header("User-Agent", USER_AGENT)
            .header("Authorization", &auth_header)
            .form(&form)
    })
    .await
    .map_err(|e| AppError::Fetch {
        url: edit_url.clone(),
        message: e.to_string(),
    })?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Fetch {
            url: edit_url,
            message: format!("HTTP {status}: {}", truncate_chars(body.trim(), 300)),
        });
    }

    Ok(())
}

async fn client_login(
    client: &Client,
    base_url: &str,
    username: &str,
    api_password: &str,
    options: FetchOptions,
) -> Result<String> {
    if username.trim().is_empty() || api_password.trim().is_empty() {
        return Err(AppError::Fetch {
            url: format!("{base_url}/accounts/ClientLogin"),
            message:
                "google_reader username or api_password is empty (check your environment variables)"
                    .to_string(),
        });
    }

    let endpoint = format!("{base_url}/accounts/ClientLogin");
    let form = [("Email", username), ("Passwd", api_password)];

    let resp = send_with_retry(&endpoint, options.retry, || {
        client
            .post(&endpoint)
            .timeout(options.timeout)
            .header("User-Agent", USER_AGENT)
            .form(&form)
    })
    .await
    .map_err(|e| AppError::Fetch {
        url: endpoint.clone(),
        message: e.to_string(),
    })?;

    let status = resp.status();
    let body = resp.text().await.map_err(|e| AppError::Fetch {
        url: endpoint.clone(),
        message: e.to_string(),
    })?;
    if !status.is_success() {
        return Err(AppError::Fetch {
            url: endpoint,
            message: format!(
                "ClientLogin HTTP {status}: {}",
                truncate_chars(body.trim(), 200)
            ),
        });
    }

    parse_client_login_auth(&body).ok_or_else(|| AppError::Fetch {
        url: endpoint,
        message: "missing Auth= token in ClientLogin response".to_string(),
    })
}

fn parse_client_login_auth(body: &str) -> Option<String> {
    body.lines()
        .find_map(|line| line.trim().strip_prefix("Auth="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_stream_contents(
    payload: &Value,
    limit: usize,
    seen_keys: Option<&HashSet<String>>,
) -> (String, Vec<String>) {
    let mut lines = Vec::new();
    let mut new_ids = Vec::new();

    if let Some(items) = payload["items"].as_array() {
        for item in items {
            if lines.len() >= limit {
                break;
            }
            let Some(id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if seen_keys.is_some_and(|seen| seen.contains(id)) {
                continue;
            }

            let title = item["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("(untitled)");
            let link = item["canonical"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|v| v["href"].as_str())
                .or_else(|| {
                    item["alternate"]
                        .as_array()
                        .and_then(|arr| arr.first())
                        .and_then(|v| v["href"].as_str())
                })
                .unwrap_or("");
            let origin = item["origin"]["title"]
                .as_str()
                .map(str::trim)
                .unwrap_or("");
            let date = item["published"]
                .as_i64()
                .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
                .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_default();
            let raw_summary = item["summary"]["content"]
                .as_str()
                .or_else(|| item["content"]["content"].as_str())
                .unwrap_or("");
            let summary = truncate_chars(&html_to_text(raw_summary), 400);

            let origin_tag = if origin.is_empty() {
                String::new()
            } else {
                format!(" [{origin}]")
            };
            lines.push(format!(
                "- **{title}**{origin_tag} ({date}) {link}\n  {summary}"
            ));
            new_ids.push(id.to_string());
        }
    }

    let content = if lines.is_empty() && seen_keys.is_some() {
        "(No new items since last run.)".to_string()
    } else {
        lines.join("\n")
    };
    (content, new_ids)
}

fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if is_unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_stream_shorthands_and_encodes_segments() {
        assert_eq!(
            resolve_stream_path("all"),
            "user/-/state/com.google/reading-list"
        );
        assert_eq!(
            resolve_stream_path("starred"),
            "user/-/state/com.google/starred"
        );
        assert_eq!(
            resolve_stream_path("category:Tech & AI"),
            "user/-/label/Tech%20%26%20AI"
        );
        assert_eq!(
            resolve_stream_path("label:DeepRead"),
            "user/-/label/DeepRead"
        );
        assert_eq!(
            resolve_stream_path("feed:https://example.com/rss"),
            "feed/https%3A%2F%2Fexample.com%2Frss"
        );
        assert_eq!(
            resolve_stream_path("user/-/label/Custom"),
            "user/-/label/Custom"
        );
    }

    #[test]
    fn parses_client_login_and_filters_seen_stream_items() {
        let auth = parse_client_login_auth("SID=user/1\nLSID=null\nAuth=abc/token123\n");
        assert_eq!(auth.as_deref(), Some("abc/token123"));

        let payload = json!({
            "items": [
                {
                    "id": "tag:google.com,2005:reader/item/1",
                    "title": "Seen Story",
                    "published": 1764140400,
                    "canonical": [{ "href": "https://example.com/1" }],
                    "origin": { "title": "Blog A" },
                    "summary": { "content": "<p>Old</p>" }
                },
                {
                    "id": "tag:google.com,2005:reader/item/2",
                    "title": "Fresh Story",
                    "published": 1764144000,
                    "canonical": [{ "href": "https://example.com/2" }],
                    "origin": { "title": "Blog B" },
                    "summary": { "content": "<p>Hello &amp; <b>world</b></p>" }
                }
            ]
        });

        let mut seen = HashSet::new();
        seen.insert("tag:google.com,2005:reader/item/1".to_string());

        let (content, ids) = parse_stream_contents(&payload, 10, Some(&seen));
        assert!(!content.contains("Seen Story"));
        assert!(content.contains("**Fresh Story** [Blog B]"));
        assert!(content.contains("Hello & world"));
        assert_eq!(ids, vec!["tag:google.com,2005:reader/item/2".to_string()]);
    }
}
