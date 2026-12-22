# fix(process): preserve process identity through DST fallback

## What changed

Read process start times from `ps` in UTC and parse them explicitly as UTC while retaining the C locale and inherited environment. Extend the existing locale regression with both occurrences of a repeated Europe/Madrid hour.

## Why

Ambiguous local timestamps could be interpreted one hour early during daylight saving fallback. Cleanup then missed live diagnostic descendants, and launch admission treated a live lane as a reused PID and exceeded the process cap.

## Decisions

Use the shared process timestamp fix authorized by issue #842 decision D2. Keep cleanup, admission and their existing assertions unchanged.
