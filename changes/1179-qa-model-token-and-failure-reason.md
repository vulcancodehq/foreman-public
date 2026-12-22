# fix(visual): authenticate QA with a dedicated model token

## What changed

QA assessment and reference coverage use a QA-owned mode-600 subscription-token file and refuse before starting Claude when it is unavailable or unsafe. Backend failures expose fixed, credential-free causes through Foreman's coverage result. Setup documents provisioning, renewal and restart behavior.

## Why

The QA account has no desktop login, so a restart left its login keychain locked and model requests opened password prompts while hiding the cause.

## Decisions

Use the established CLAUDE_CODE_OAUTH_TOKEN environment route, with no user settings or keychain fallback. The coordinator verifies the locked-keychain live request after merge.
