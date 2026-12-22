# fix(foremand): use last_sync_at as delta sync watermark instead of newest stored row

## What changed

Delta sync now fetches issues and pull requests using the repository's last completed sync as its starting point. The first sync fetches issues without a time cutoff, even if webhooks have already stored some.

## Why

A newer webhook could cause pagination to stop before reaching an older change that GitHub had never delivered. A subsequent ETag match could leave that change missing indefinitely.
