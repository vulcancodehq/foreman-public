# feat(init): open and verify the configuration PR

## What changed

`foreman init --pr` previews or opens a configuration PR, verifies its files, and arms auto-merge after the contract gates pass.

## Why

Founders can complete configuration setup without manual Git and PR steps.

## Decisions

The setup branch is reused for an existing open PR and never overwritten on origin.
