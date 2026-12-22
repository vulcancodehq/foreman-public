# refactor(tests): replace package prose pins with mechanical checks

## What changed

Pair checks the packaged comment-check files and command token. Workflow checks delegation action names as whole tokens in standalone references and contracts. Embedded stage equality remains covered by the embedding check alone.

## Why

Skill sentence edits should pass without weakening command, delegation-marker or helper behaviour coverage. Removed prose-only tests and duplicate embedded-copy assertions no longer pin wording.
