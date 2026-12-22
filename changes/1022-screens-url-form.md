# fix(pair): require author screens URLs that render in private repositories

## What changed

Pair counts author Screens images only when they use a same-repository GitHub blob URL pinned to a full commit SHA with `?raw=true`. The implement skill and documentation specify that form and use the remote head returned by the pictures push.

## Why

Raw GitHub image URLs do not use the reader's GitHub session, leaving private-repository PR screens inaccessible while the former gate accepted them.

## Decisions

The gate checks URL form and repository identity without new GitHub calls. It counts at least one matching image, preserves the existing trusted UI classification and fence handling, and leaves file existence checks outside scope.
