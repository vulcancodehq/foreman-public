# feat(lanes): configure delegated reviewer accounts and pin review issuer

## What changed

Lane identity accepts optional reviewer and broker accounts with field-specific validation. Every launcher path carries configured reviewer forwarding settings. The boundary no longer copies the reviewer OAuth token from model-env.json into a lane. CI profile diagnosis and doctor enforce the configured reviewer App id for the required Pair review check where the repository requires review. Configuration explanation preserves other groups on invalid identity, and sweep reports a refusal before recording a dispatch.

## Why

Review credentials belong outside the implementer account, and required review checks must come from the intended reviewer App.
