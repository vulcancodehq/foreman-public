# feat(cli): add a root-owned roles file and a validated foreman roles command

## What changed

`foreman roles show` prints the model, effort and harness of the implementer, designer, reviewer and Visual QA roles from `/etc/foreman/roles.json`. `foreman roles set` validates a role's model and effort against the model catalogue, then writes the file through a new root helper, `foreman-roles-helper`, run with `sudo -n`. The helper ships as the share asset `share/foreman/libexec/foreman-roles-helper`. `foreman_ipc::roles` holds the role rules and the one reader that foremand, foreman-reviewerd and foreman-qad will share. No component reads the file yet.

## Why

Role selection was spread over up to eight files with three naming schemes. One root-owned file, written only through a validated helper, keeps lanes, the reviewer and the QA account out and gives the founder one command.

## Decisions

The request and reply of the helper live in `foreman_ipc::roles` beside the reader, so the CLI and the helper share one definition. The helper reads the existing file through the shared reader while it holds the lock on the pinned `/etc/foreman` descriptor; it writes and renames relative to that descriptor. A failed directory sync after the rename still reports the write, because the file has already changed.
