# fix(visual-qa): delegate acceptance for Refs-linked PRs

## What changed

Acceptance-only PRs without closing issues resolve their grant subject from line-level same-repository Refs links or a ledger-confirmed issue branch. Conflicting or absent subjects retain the founder bypass and explain the cause. Live attestation checks preserve the previewed head and closing list.

## Why

Recipe and scenario PRs use Refs to keep the product issue open until implementation lands. A covering acceptance-change grant should authorize those acceptance-only PRs.

## Decisions

Keep the closing-issue path first and do not override multiple closing issues. Confirm branch fallback against the read-only lane ledger; a single Refs link conflicting with it is ambiguous. Reuse the existing grant, decision marker and attestation format.
