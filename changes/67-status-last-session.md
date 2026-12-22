# feat(status): show the last foreman run session

## What changed

Status reads the last run session record, shows it in human and JSON output, and alerts on failed or timed out sessions.

## Why

A failed coordinator session should be visible to the founder without reading run stderr.

## Decisions

Missing or malformed last records display as no session; the reader does not repair records or write local state.
