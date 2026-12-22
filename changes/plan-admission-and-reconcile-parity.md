# fix(foremand): align plan/launch attempt budgets, reconcile goal validation, and refine base matching

## What changed

Online plans now hold issues after three exited attempts, just as launch does. PR attention keeps the previous lane when a later launch fails before creating a process.

Reconcile validates `--under` roots and hierarchy data before listing actions. Refine accepts a matching full SHA or a prefix of at least seven hex characters in both apply and refresh.

## Why

Plans could recommend work that launch would refuse. Failed provisioning could hide a parked PR owner, invalid goals could look like an empty queue, and a current base could trigger an unnecessary comparison or rewrite.

## Decisions

Plan and launch share one count of exited lanes. Reconcile resolves each goal once, includes matching closed issues, and keeps roots and stored descendants for `--under`-only goals. Refine compares against the full head and continues to write seven-character bases.
