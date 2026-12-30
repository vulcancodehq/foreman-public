# fix(pair): read settled PR state before watching events

## What changed

Without `--since-seq`, `pair wait-checks` and `pair land` read the pull request's stored state and the event cursor together before they subscribe. They exit at once with the documented status code when the requested head has already settled, or when the pull request has a different head. Otherwise they wait for events after that cursor.

`foremand` serves this read as `pr.status` on the founder and lane sockets. On the lane socket, the capability limits it to the lane's repository and, once the lane has a recorded pull request, to that pull request.

## Why

Both commands started at the current event cursor without checking the current state. Check, merge and close events fire once, so a head that had already settled hung until the timeout.

## Decisions

- One SQLite read transaction returns the lane's pull request binding, the state and the cursor, so no transition can fall between them.
- An error or malformed response from `pr.status`, unreadable stored checks, or invalid stored repository configuration exits `2`. The commands never fall back to the event stream.
- A stored merge or close settles only the requested head. If another head merged, the commands report `head_changed`.
- `wait-checks` now exits `9` (`closed`) for a closed pull request and for a close event, as `land` does.
