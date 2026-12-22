# fix(ingress): prevent stale issue webhooks from undoing newer state

## What changed

- An issue or comment webhook older than the stored issue changes nothing. Its delivery reports `stale_out_of_order_issue_event`.
- A sync that was already reading issues when a newer change arrived no longer overwrites that change.
- After a founder command changes an issue, GitHub's webhooks for that change never undo it, even when several changes share one second.
- `deleted` and `transferred` webhooks always close the stored issue, whatever their time.

## Why

`foremand` stored whichever version of an issue arrived last. Two webhooks that finished out of order, or a command that wrote an issue twice, could briefly bring back an old label or state. Founder commands also stored the local clock, so their rows could not be compared with GitHub's times.

## Decisions

- One rule covers webhooks, sync and founder commands: an issue's `updated_at` holds only GitHub's time, and an older version never replaces a newer one. A webhook without a time never replaces a dated issue.
- GitHub's times have one-second resolution. When two versions differ but share a time, `foremand` reads the issue from GitHub. It applies the answer only if nothing wrote its own copy meanwhile, not even a webhook that repeated the same content. Otherwise it compares again, up to three times. If the read fails, returns an older version or keeps being overtaken, the delivery or sync fails and can be retried.
- `foremand` counts the writes to each issue in memory to notice those changes. Nothing new is stored in SQLite.
- A reply from GitHub that lacks a field `foremand` stores is an error, so it cannot blank a stored issue. Only an empty answer, or one about another issue, counts as a missing issue. The reply to an edit may omit the body, type or milestone, as GitHub's API allows. `foremand` then reads the issue, and the edit counts only if that read is at least as recent.
- If GitHub no longer has an issue that is already stored as closed, a late webhook or sync for it is skipped.
- Commands that edit or close an issue store the whole issue from GitHub's reply, or from the read that checks the body if that is newer. A change someone else made during the command is therefore kept, and later steps of the command see it.
- GitHub returns no time for label changes, so `foremand` reads the issue after each one. That is one more request per label change.
- A command reports success only if the issue `foremand` then holds shows the change. This covers bodies, labels, types, milestones, closing an issue and adopting a design.
- A command removes `needs: decision` or `needs: human` only while the issue still has the body its checks passed on. If someone overwrites the body earlier in the command, the gate stays. If that happens during the removal itself, the command reports a failed or partial result. `refine` stops its label changes in the same way.
- If a comparison with GitHub fails after part of a command has succeeded, the command still reports which steps were done.
- If GitHub's reply to an edit, or the read after a label change, has no valid time, the command reports an error instead of success. A new issue is stored with time 0 instead, because an error would lose its number.
- The plain issue upserts are now available only to tests, so production code cannot skip the comparison.

## Known limits

- If an older version of `foremand` stored an issue with a local time later than GitHub's, updates before that time are skipped. The next change on GitHub after that time corrects the issue.
