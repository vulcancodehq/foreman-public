# fix(foremand): keep test daemons off the host's sidecar sockets

## What changed

In test builds, `ForemandBuilder` places sidecar sockets that a test does not configure in the test daemon's control directory. It refuses to start with `InvalidConfig` when a sidecar or broker socket resolves under `/var/run/foreman`, or cannot be resolved, unless the test calls `allow_system_sidecar_endpoints`. The new `SidecarEndpoints::in_dir` replaces the partly isolated endpoints that tests built from the system defaults.

## Why

On a Mac with Foreman installed, tests that omitted some sidecar endpoints could poll the running sidecars or send them cancellation requests.

## Decisions

- The default and the refusal exist only under `test` or the `test-support` feature. Release builds of `foremand` keep the system socket paths.
- A test that sets its own `broker_socket_path` still reaches that broker without naming the other endpoints.
- The refusal also compares directory identity, so another spelling of `/var/run/foreman` on a case-insensitive volume is refused. The shared path check that production clients use is unchanged.
