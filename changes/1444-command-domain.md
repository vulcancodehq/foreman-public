# refactor(cli): move domain code out of command modules

## What changed

Move command domain logic and shared helpers into their owning modules, and point domain callers and tests at those modules. Keep command entry points, dependency injection, output formats and lazy command loading intact. Enforce the command import boundary with a mechanical check.

## Why

Domain modules should depend on their domain's interfaces rather than command wrappers. This makes the dependency direction explicit while preserving the CLI contract.
