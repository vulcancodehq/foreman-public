# fix(lanes): fetch bare mirrors from GitHub HTTPS when checkout_path is local

## What changed

Foreman uses authenticated GitHub HTTPS for mirrors of registered local working checkouts when repository credentials are available. Mirror refreshes and lane checkouts use the same origin. Offline checkouts and local bare sources continue to work from disk.

## Why

A lane can start from a commit that reached GitHub before the founder's checkout fetched it.

## Decisions

Foreman builds the HTTPS URL from the registered repository slug and passes credentials through Git's transient configuration. Lane checkouts still copy their Git objects from the local mirror.
