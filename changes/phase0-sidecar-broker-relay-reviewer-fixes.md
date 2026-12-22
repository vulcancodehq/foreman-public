# fix(sidecars): harden brokerd ping/mlock, relayd headers/O(N) scan/validation, and reviewerd error handling

## What changed

- **`foreman-github` & `foreman-brokerd`**:
  - `broker.ping` now returns only minimal liveness fields (`status`, `generation`, `role`) to untrusted `LanePrimary` and `LaneRouted` peers instead of leaking the repository allowlist, permission maps, and secret-loaded flags; trusted internal roles (`Founder`, `Relay`, `Reviewer`, `Qa`) retain full telemetry (`docs/isolation.md` updated).
  - Added `AppTokenCache::get_token_with_pem_bytes` in `foreman-github` so `GitHubTokenIssuer::issue_installation_token` borrows `mlock`-protected PEM bytes directly without copying the PEM onto the unlocked heap on cache hits or misses.
  - `MlockedBuffer::new` is now fallible (`io::Result<Self>`), validating `isize::try_from(alloc_len)` and zeroizing input bytes on overflow or `mmap` failure; added `LockedCapabilitySecret::try_generate` / `try_from_array` and `BrokerSecrets::try_generate` so `BrokerConfig::load_secrets` and all secret file loaders propagate allocation errors instead of panicking.
- **`foreman-relayd`**:
  - `UpstreamProxy::forward_rest` no longer duplicates `accept` or `x-github-api-version` headers when the caller provides them.
  - Bearer `Authorization` header strings in `forward_rest` and `forward_graphql` are wrapped in `Zeroizing<String>` and dropped before awaiting I/O; 403 error bodies are scrubbed before converting to `String` for secondary rate-limit detection.
  - `GitUpstreamStream` now scans incoming Git Smart-HTTP chunks incrementally (`O(N)` with overlap boundary tracking) instead of rescanning the full pending buffer on every TCP chunk.
  - `RelayRpcHandler::handle_request` now runs `req.validate()` before dispatching streaming `relay.git` requests.
- **`foreman-reviewerd`**:
  - `was_refused` now unwraps `GitHubError::Shared` via `error.root_cause()` and matches exhaustively without a `_ => true` wildcard, treating only definite client-side/pre-commit refusals as unposted and preserving rounds/replies on `Transport`, `Json`, `5xx`, `408`/`499`, and `Shared`-wrapped transient errors.

## Why

Eliminates sidecar information disclosure, unlocked-heap PEM copies, panic-on-`mmap` failure, duplicate GitHub REST headers, `O(N^2)` Git stream scanning, protocol envelope bypass on `relay.git`, and misclassified transient GitHub failures in `foreman-reviewerd`.
