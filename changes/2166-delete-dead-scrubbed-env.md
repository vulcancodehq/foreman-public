# refactor(reviewerd): delete the unused scrubbed env builder

## What changed

`foreman-runtime` no longer has `ScrubbedEnvBuilder`, and `foreman-reviewerd` no longer has `build_scrubbed_backend_env`. Tests that only covered them are gone.

## Why

Only tests called them. Reviewer backends build their environment through `build_scrubbed_backend_env_for`, which is unchanged.
