# docs(lanes): reserve live checks for the coordinator

## What changed

The implementer lane note assigns live `run_surface` checks to the coordinator after merge and forbids lanes from starting live Foreman coordinator commands or Claude coordinator sessions. It allows tests and dry runs against synthetic or injected repositories, and directs lanes to describe needed live checks in the PR.

## Why

A lane ran `foreman run` while checking its own work, taking the coordinator's run lock and potentially launching other lanes or writing through the app.
