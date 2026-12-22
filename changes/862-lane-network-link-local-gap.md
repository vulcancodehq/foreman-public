# fix(doctor): treat IPv6 link-local reachability as an informational gap

## What changed

Lane network diagnostics accept a reachable host IPv6 link-local probe when all blocking classes are blocked. Results name link-local and high loopback ports as informational gaps, while unavailable or malformed evidence remains unknown. Setup, isolation and command documentation describe the PF limitation and advise binding founder services to loopback.

## Why

macOS PF does not filter connections to the host's own IPv6 link-local address. Reporting this gap as missing made a correctly installed rule fail doctor and obscured regressions in the other destination classes.
