# fix(foremand): normalize blank check issuers and unknown App IDs

## What changed

Live, webhook and delta check runs now use the same issuer rule: the App slug, or the App name when the slug is missing or blank. A check run whose App ID is missing, invalid or zero now has no App ID, so a PR check summary names only a real competing App.

## Why

A delta check run with a blank slug lost its issuer even when the App had a name. A check run without a usable App ID was reported as `GitHub App 0`, which could hide a real competing App.
