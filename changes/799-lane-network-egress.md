# feat(doctor): probe lane network isolation

## What changed

Doctor reports lane-network from throwaway TCP listeners probed through the lane boundary. Probes cover IPv4 and IPv6, choosing loopback ports below 49152. Setup documents the per-user macOS PF anchor under com.apple/, explicit test-service ports and a boot procedure for founder verification.

## Why

Lane accounts need protection from the founder's local services, private LAN and tailnet. Missing or inconclusive evidence must not imply protection.

## Decisions

The host firewall remains a founder step. Loopback ports 49152 and above stay open for test servers, also exposing founder services on those ports; doctor reports this informational gap and never certifies complete isolation. Public egress and allowed services receive manual verification; synthetic tests establish doctor classification only.
