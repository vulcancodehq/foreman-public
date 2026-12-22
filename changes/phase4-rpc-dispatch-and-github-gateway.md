# refactor(foremand): share RPC dispatch and type GitHub tracker responses

## What changed

Foreman daemon handlers use shared RPC dispatch and typed GitHub responses. Repository-scoped REST reads accept query strings and follow pagination for check runs and issue comments. Project sync skips items whose Status already matches the derived target.

## Why

Measurement decisions and publication checks need results beyond the first GitHub page. Skipping unchanged project items saves a mutation for each item already in sync.

## Decisions

Paginated REST reads fail if the page limit is reached with more data available. Project items without a current Status option ID still receive an update.
