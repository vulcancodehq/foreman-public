# fix(e2e): count IPv6 probes on hosts without IPv6

## What changed

On a host without an IPv6 route, the offline fence of `scripts/macos-e2e` now adds a temporary address, `2001:db8::2`, to `lo0` before it routes `2001:db8::/32` there. Lowering the fence removes the route, then the address. If `lo0` already has that address, the fence uses it and leaves it in place. A host that already routes IPv6 stays unchanged.

The fence now fails when the kernel refuses to add or delete that route.

Each verified probe now moves the PF baseline at once. If a later probe fails, the final egress check no longer reports the packets of the earlier ones as unexpected. It still reports every other blocked packet.

## Why

The first hosted `macos-15` run passed the IPv4 probe, then failed with `PF counted no ipv6 packet of foreman-lane on its rule`. GitHub's runners have no IPv6 connectivity. With only `::1` and `fe80::1%lo0` on `lo0`, macOS sends from the link-local address, and PF cannot match that packet to the account that sent it. The same run then counted the verified IPv4 packet as unexpected.

## Decisions

- The address comes from the RFC 3849 documentation prefix and has a 128-bit prefix length. Both IPv6 probes stay on `lo0`.
- `route` exits with 0 even when the kernel refuses a change, so the fence reads its output.
- The explanation of the missing count comes from Apple's published kernel source. The next hosted run must confirm it.
