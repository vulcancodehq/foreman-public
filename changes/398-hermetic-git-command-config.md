# test(hermetic): clear inherited command-scope Git configuration

## What changed

The Foreman test bootstrap clears inherited Git command configuration, including numbered keys and values and GIT_CONFIG_PARAMETERS. A subprocess reproduction covers both ways of inheriting an SSH-to-HTTPS URL rewrite.

## Why

Lane URL rewrites must not change synthetic origins observed by tests. Context URL assertions remain unchanged.
