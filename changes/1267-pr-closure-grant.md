# feat(pr-close): delegate superseded PR closure through authority grants

## What changed

Add the `pr-closure` authority class, including autonomous roles and Workflow vocabulary. Delegated PR closure records its decision and receipt, disarms auto-merge, rechecks the target and running ownership, then closes without merging. Dry runs validate the same inputs without writes.

## Why

Coordinators with current delegated authority can retire superseded pull requests without a founder disarming them manually. Founder closure and running-lane protection remain available.
