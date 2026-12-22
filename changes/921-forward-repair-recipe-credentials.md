# fix(pair): forward declared recipe credentials through repair verification

## What changed

Repair resolves the selected check's credentials from its pinned recipe and forwards their invoking-environment values to replay and assessment children. Missing, empty or reserved credentials refuse before admitting a new round or retry attempt. Scenario children retain the existing environment allowlist, and credentials stay out of repair state and reports.

## Why

Credential-declaring checks previously blocked every repair verification after spending a round because repair dropped their credentials from child environments.
