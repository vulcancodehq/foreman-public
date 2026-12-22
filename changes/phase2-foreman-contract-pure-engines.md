# refactor(contract): share pure performance and issue rules

## What changed

`foreman-contract` now judges performance observations, extracts closing issue numbers, and validates Epic closure reviews. The daemon supplies its resolved ticket, observation and issue data to those rules.

## Why

Keeping these rules in the contract crate gives callers one implementation they can run without daemon state or I/O.
