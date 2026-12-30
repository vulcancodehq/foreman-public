# refactor(foremand): default mirror authentication to a no-op provider

## What changed

`LaneLifecycle` no longer reads `FOREMAN_GITHUB_TOKEN`, `GH_TOKEN` or `GITHUB_TOKEN` from the process environment when no mirror authentication provider is supplied. It uses a no-op provider instead, so a private fetch without an explicit provider fails closed. `EnvMirrorAuthProvider` is removed.

The `foremand` startup wiring is unchanged: the token named by `--github-token-env` (`FOREMAN_GITHUB_TOKEN` by default) and broker installation tokens still reach mirrors through `ControlPlaneTokenProvider`.

## Why

The fallback was undocumented and hid which credential a mirror fetch used.
