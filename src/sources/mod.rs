pub mod google_reader;
pub mod html;
pub mod rss;
pub mod url;

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::Client;
use tokio::task::JoinSet;
use tracing::warn;

use crate::config::{ReaderConfig, SourceConfig};
use crate::error::{AppError, Result};
use crate::http::RetryPolicy;
use crate::store::{SeenSourceItem, Store};

pub use google_reader::MarkReadBatch;
pub use html::{html_to_text, truncate_chars};

pub(crate) const USER_AGENT: &str = "llm-to-rss/0.1 (+https://github.com)";
const DEFAULT_MAX_CHARS: usize = 12_000;
const DEFAULT_RSS_LIMIT: usize = 15;
const DEFAULT_GREADER_LIMIT: usize = 25;

#[derive(Debug, Clone, Copy)]
pub struct FetchOptions {
    pub timeout: Duration,
    pub retry: RetryPolicy,
    pub fail_on_source_error: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            retry: RetryPolicy::default(),
            fail_on_source_error: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchedSource {
    pub name: String,
    pub url: String,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct FetchOutput {
    pub sources: Vec<FetchedSource>,
    pub new_seen_items: Vec<SeenSourceItem>,
    pub tracked_incremental_sources: usize,
    pub mark_read_batches: Vec<MarkReadBatch>,
}

struct SingleSourceResult {
    source: FetchedSource,
    new_seen_items: Vec<SeenSourceItem>,
    tracked_incremental_source: bool,
    mark_read: Option<MarkReadBatch>,
}

/// Fetch all configured pre-fetcher sources (`url`, `rss`, `google_reader`) concurrently while
/// preserving their declared YAML order in the rendered prompt.
pub async fn fetch_sources(
    client: &Client,
    feed_id: &str,
    sources: &[SourceConfig],
    readers: &BTreeMap<String, ReaderConfig>,
    store: &Store,
    options: FetchOptions,
) -> Result<FetchOutput> {
    if sources.is_empty() {
        return Ok(FetchOutput::default());
    }

    let mut set = JoinSet::new();
    for (idx, src) in sources.iter().cloned().enumerate() {
        let client = client.clone();
        let feed_id = feed_id.to_string();
        let readers = readers.clone();
        let store = store.clone();
        set.spawn(async move {
            let res = fetch_one(&client, &feed_id, src, &readers, &store, options).await;
            (idx, res)
        });
    }

    let mut ordered: Vec<Option<SingleSourceResult>> = (0..sources.len()).map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        let (idx, res) = joined.map_err(|e| AppError::Fetch {
            url: feed_id.to_string(),
            message: format!("source fetch task failed: {e}"),
        })?;
        match res {
            Ok(item) => ordered[idx] = Some(item),
            Err(err) => {
                set.abort_all();
                return Err(err);
            }
        }
    }

    let mut output = FetchOutput {
        sources: Vec::with_capacity(sources.len()),
        new_seen_items: Vec::new(),
        tracked_incremental_sources: 0,
        mark_read_batches: Vec::new(),
    };
    for item in ordered.into_iter().flatten() {
        output.sources.push(item.source);
        output.new_seen_items.extend(item.new_seen_items);
        if item.tracked_incremental_source {
            output.tracked_incremental_sources += 1;
        }
        if let Some(batch) = item.mark_read {
            output.mark_read_batches.push(batch);
        }
    }

    Ok(output)
}

async fn fetch_one(
    client: &Client,
    feed_id: &str,
    src: SourceConfig,
    readers: &BTreeMap<String, ReaderConfig>,
    store: &Store,
    options: FetchOptions,
) -> Result<SingleSourceResult> {
    match src {
        SourceConfig::Url {
            name,
            url: target_url,
            max_chars,
            headers,
        } => {
            match url::fetch(
                client,
                &target_url,
                max_chars.unwrap_or(DEFAULT_MAX_CHARS),
                &headers,
                options,
            )
            .await
            {
                Ok(content) => Ok(SingleSourceResult {
                    source: FetchedSource {
                        name,
                        url: target_url,
                        content,
                    },
                    new_seen_items: Vec::new(),
                    tracked_incremental_source: false,
                    mark_read: None,
                }),
                Err(err) if !options.fail_on_source_error => {
                    warn!(
                        feed_id = %feed_id,
                        source = %name,
                        url = %target_url,
                        error = %err,
                        "URL source fetch failed; continuing"
                    );
                    Ok(SingleSourceResult {
                        source: FetchedSource {
                            name,
                            url: target_url,
                            content: format!("[Source unavailable: {err}]"),
                        },
                        new_seen_items: Vec::new(),
                        tracked_incremental_source: false,
                        mark_read: None,
                    })
                }
                Err(err) => Err(err),
            }
        }
        SourceConfig::Rss {
            name,
            url: target_url,
            limit,
            only_new,
        } => {
            let seen_keys = if only_new {
                Some(store.seen_item_keys(feed_id, &target_url)?)
            } else {
                None
            };

            match rss::fetch(
                client,
                &target_url,
                limit.unwrap_or(DEFAULT_RSS_LIMIT),
                seen_keys.as_ref(),
                options,
            )
            .await
            {
                Ok((content, new_keys)) => {
                    let new_seen_items = if only_new {
                        new_keys
                            .into_iter()
                            .map(|item_key| SeenSourceItem {
                                source_url: target_url.clone(),
                                item_key,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    Ok(SingleSourceResult {
                        source: FetchedSource {
                            name,
                            url: target_url,
                            content,
                        },
                        new_seen_items,
                        tracked_incremental_source: only_new,
                        mark_read: None,
                    })
                }
                Err(err) if !options.fail_on_source_error => {
                    warn!(
                        feed_id = %feed_id,
                        source = %name,
                        url = %target_url,
                        error = %err,
                        "RSS source fetch failed; continuing"
                    );
                    Ok(SingleSourceResult {
                        source: FetchedSource {
                            name,
                            url: target_url,
                            content: format!("[Source unavailable: {err}]"),
                        },
                        new_seen_items: Vec::new(),
                        tracked_incremental_source: false,
                        mark_read: None,
                    })
                }
                Err(err) => Err(err),
            }
        }
        SourceConfig::GoogleReader {
            name,
            reader,
            base_url,
            username,
            api_password,
            stream,
            unread_only,
            since_hours,
            limit,
            only_new,
            mark_as_read,
        } => {
            let reader_cfg = match reader.as_deref() {
                Some(reader_name) => Some(readers.get(reader_name).ok_or_else(|| {
                    AppError::Config(format!(
                        "feed '{feed_id}' source '{name}' references unknown reader '{reader_name}'"
                    ))
                })?),
                None => None,
            };

            let resolved_base = base_url
                .or_else(|| reader_cfg.map(|r| r.base_url.clone()))
                .ok_or_else(|| {
                    AppError::Config(format!(
                        "feed '{feed_id}' google_reader source '{name}' is missing base_url"
                    ))
                })?;
            let resolved_user = username
                .or_else(|| reader_cfg.map(|r| r.username.clone()))
                .unwrap_or_default();
            let resolved_pass = api_password
                .or_else(|| reader_cfg.map(|r| r.api_password.clone()))
                .unwrap_or_default();

            let source_key = google_reader::seen_source_key(&resolved_base, &stream);
            let display_url = format!(
                "{} ({})",
                resolved_base.trim_end_matches('/'),
                stream.trim()
            );
            let seen_keys = if only_new {
                Some(store.seen_item_keys(feed_id, &source_key)?)
            } else {
                None
            };

            let params = google_reader::GoogleReaderParams {
                base_url: resolved_base,
                username: resolved_user,
                api_password: resolved_pass,
                stream,
                unread_only,
                since_hours,
                limit: limit.unwrap_or(DEFAULT_GREADER_LIMIT),
                mark_as_read,
            };

            match google_reader::fetch(client, &params, seen_keys.as_ref(), options).await {
                Ok(res) => {
                    let new_seen_items = if only_new {
                        res.new_item_ids
                            .into_iter()
                            .map(|item_key| SeenSourceItem {
                                source_url: source_key.clone(),
                                item_key,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    Ok(SingleSourceResult {
                        source: FetchedSource {
                            name,
                            url: display_url,
                            content: res.content,
                        },
                        new_seen_items,
                        tracked_incremental_source: only_new,
                        mark_read: res.mark_read,
                    })
                }
                Err(err) if !options.fail_on_source_error => {
                    warn!(
                        feed_id = %feed_id,
                        source = %name,
                        url = %display_url,
                        error = %err,
                        "Google Reader source fetch failed; continuing"
                    );
                    Ok(SingleSourceResult {
                        source: FetchedSource {
                            name,
                            url: display_url,
                            content: format!("[Source unavailable: {err}]"),
                        },
                        new_seen_items: Vec::new(),
                        tracked_incremental_source: false,
                        mark_read: None,
                    })
                }
                Err(err) => Err(err),
            }
        }
    }
}
