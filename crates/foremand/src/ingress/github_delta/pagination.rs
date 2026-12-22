use foreman_git::RepoSlug;
use foreman_github::{AuthScope, CacheOutcome, EtagCacheKey, RequestOptions};
use serde::de::DeserializeOwned;

use crate::error::ForemandResult;

use super::{DeltaFetchOutcome, GitHubDeltaClient, MAX_SYNC_PAGES};
const WATERMARK_SKEW_SECS: i64 = 60;
const ETAG_SENTINEL_BODY: &[u8] = b"  [ ]  ";

pub(super) struct DeltaPages<P, W, T> {
    pub(super) path: P,
    pub(super) convert: fn(Vec<W>) -> Vec<T>,
    pub(super) updated_at: fn(&T) -> i64,
}

impl GitHubDeltaClient {
    pub(super) async fn fetch_etag_paginated<W: DeserializeOwned, T>(
        &self,
        slug: &RepoSlug,
        etag: Option<&str>,
        watermark_unix: Option<i64>,
        pages: DeltaPages<impl Fn(usize) -> String, W, T>,
    ) -> ForemandResult<DeltaFetchOutcome<Vec<T>>> {
        let DeltaPages {
            path: page_path,
            convert,
            updated_at: updated_at_of,
        } = pages;
        let first_path = &page_path(1);
        let (outcome, cache_key) = self
            .tokens
            .request(slug, &self.client, |token| async move {
                let cache = self.client.etag_cache();
                let key = EtagCacheKey::new(AuthScope::from_token(&token), first_path);
                if let Some(persisted) = etag {
                    cache.insert(
                        key.clone(),
                        persisted.to_owned(),
                        ETAG_SENTINEL_BODY.to_vec(),
                    );
                } else {
                    cache.remove(&key);
                }
                let result = self
                    .client
                    .get_conditional::<Vec<W>>(&token, first_path, RequestOptions::default())
                    .await;
                if result.is_err() {
                    cache.remove(&key);
                }
                Ok((result?, key))
            })
            .await?;
        match outcome {
            CacheOutcome::NotModified(_) => Ok(DeltaFetchOutcome::NotModified),
            CacheOutcome::Fresh(first_page) => {
                let new_etag = self
                    .client
                    .etag_cache()
                    .get(&cache_key)
                    .filter(|e| e.body.as_slice() != ETAG_SENTINEL_BODY)
                    .map(|e| e.etag);
                self.client.etag_cache().remove(&cache_key);

                let cutoff = watermark_unix.map(|w| w.saturating_sub(WATERMARK_SKEW_SECS));
                let mut raw_len = first_page.len();
                let first_items = convert(first_page);
                let mut hit_cutoff = page_below_cutoff(&first_items, cutoff, &updated_at_of);
                let mut items = first_items;
                let mut page = 2usize;
                while raw_len >= self.page_size && page <= MAX_SYNC_PAGES && !hit_cutoff {
                    let next: Vec<W> = self.get(slug, &page_path(page)).await?;
                    raw_len = next.len();
                    let converted = convert(next);
                    hit_cutoff = page_below_cutoff(&converted, cutoff, &updated_at_of);
                    items.extend(converted);
                    page += 1;
                }
                Ok(DeltaFetchOutcome::Modified {
                    items,
                    etag: new_etag,
                })
            }
        }
    }

    pub(super) async fn fetch_paginated<W: DeserializeOwned>(
        &self,
        slug: &RepoSlug,
        page_path: impl Fn(usize) -> String,
    ) -> ForemandResult<(Vec<W>, bool)> {
        let mut all = Vec::new();
        let mut page = 1usize;
        while page <= MAX_SYNC_PAGES {
            let batch: Vec<W> = self.get(slug, &page_path(page)).await?;
            let count = batch.len();
            all.extend(batch);
            if count < self.page_size {
                return Ok((all, false));
            }
            page += 1;
        }
        Ok((all, true))
    }
}

fn page_below_cutoff<T>(
    items: &[T],
    cutoff: Option<i64>,
    updated_at_of: &impl Fn(&T) -> i64,
) -> bool {
    let Some(min_ts) = cutoff else {
        return false;
    };
    !items.is_empty()
        && items.iter().all(|item| {
            let ts = updated_at_of(item);
            ts > 0 && ts < min_ts
        })
}
