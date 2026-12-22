# fix(foremand): pass lanes their own model credential

## What changed

`foremand` checks the lane account's `model-env.json` as the lane user at each launch and resume, and the lane reads the file again as itself when it starts, adding only the credentials its model needs. A primary Claude lane gets its own Claude token, and a routed OpenRouter lane gets the route key under the name its harness reads. The values never pass through `foremand`. An unsafe file, or a routed file that sets anything besides the route key, refuses the launch and names the file.

A Claude, Codex or Antigravity lane that stops because its account has no login records `not_logged_in: exited(1)` and does not count toward the automatic attempt limit, unless an earlier run already spent that attempt. A restart while a resume prepares keeps that exemption.

## Why

The Rust `foremand` never read the credential file that setup documents, so every Claude lane on an account without a stored login exited within seconds and spent an attempt.

## Decisions

- The check happens in the lane-side command that already writes the launcher file, so a launch runs no extra `sudo` and `foremand` needs no access to lane homes. That check refuses a bad file before any process exists, and the lane adds the values itself when it starts.
- A missing file is allowed on the primary account, because Codex and Antigravity keep their own logins there. A routed lane without its key is refused, because it has no other login.
