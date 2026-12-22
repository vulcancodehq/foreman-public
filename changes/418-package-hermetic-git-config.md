# test(hermetic): clear inherited Git command configuration in Pair and Workflow tests

## What changed

The Pair and Workflow test bootstraps clear inherited Git command configuration, including numbered keys and values and GIT_CONFIG_PARAMETERS. Synthetic subprocess tests cover both forms of inherited SSH-to-HTTPS URL rewrites.

## Why

Lane URL rewrites must not change synthetic fixture origins observed by either self-contained package suite.
