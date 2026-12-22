# refactor(sidecars): share daemon startup and isolate reviewer tracks

## What changed

Broker, relay, reviewer and QA daemons use the same Unix RPC server lifecycle. Reviewer and vision subprocesses report session descriptors through the shared session executor.

Review jobs use a per-reviewer track, with existing jobs assigned to the primary track. Split reviews respect the daemon-wide and per-repository concurrency limits through concern review and verification. Reply retries bound their GitHub searches and keep uncertain replies pending when a search reaches its limit.

## Why

Common socket and session handling reduces duplicated security-sensitive code. Indexed review history and pending replies reduce SQLite work as the number of completed reviews grows.

## Decisions

The current review RPC selects the primary track. A split review keeps its admission permit throughout the job and acquires additional permits only while running concurrent concerns.
