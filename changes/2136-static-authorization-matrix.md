# test(broker): replace is_op_allowed oracle with static authorization matrix

## What changed

- Added an exhaustive static `expected_op_allowed` table in `crates/foreman-brokerd/tests/broker_isolation.rs` and made `enforces_full_peercred_caller_authorization_matrix` assert every `(PeerRole, BrokerOp)` cell against it instead of production `is_op_allowed`.
- Added a companion test comparing production `is_op_allowed` with the static table across every peer role and operation.

## Why

The authorization matrix test previously used the production policy as its own oracle, so an accidental privilege grant in `is_op_allowed` would pass the test silently.
