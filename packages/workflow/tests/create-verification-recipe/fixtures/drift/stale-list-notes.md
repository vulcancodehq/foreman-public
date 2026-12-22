# List recent notes

Source: `notes-app/server.mjs`.

## Sub-features

Read the recently created notes visible to an API user.

## How to get to it (user POV)

Request `GET /notes/recent` on the run-owned port.

## Driving it with HTTP client

Send `GET /notes/recent` and inspect the returned collection.

## Gotchas

Requires an isolated running service with notes created through its API.
