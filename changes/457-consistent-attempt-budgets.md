# fix(lanes): enforce consistent budgets and finite delegated retries

## What changed

Plan, launch, resume and replacements share one three-attempt budget evaluator. Founder recovery is explicit. Diagnosed coordinator rulings can consume a finite founder-issued retry allowance. Attempts and delegated credits are durably reserved together before a harness starts, preserving uncertain starts across restarts. Live ledger writers retain their locks regardless of age.

## Why

Exhausted single-issue lanes recorded as exited or handed back could be readmitted. Unlimited reusable retry permission or lost start records could otherwise bypass the intended budget.

## Decisions

Retry grants carry a lifetime total; spending stays in the repository ledger across revisions and replacements. Reads preserve version-1 ledgers, while reservations write version 2. Ambiguous starts remain blocked for founder reconciliation. Tracker contract and snapshot versions stay unchanged.
