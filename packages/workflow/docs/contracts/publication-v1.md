# Publication identity and boundaries (draft v1)

Read this when implementing the publisher or diagnosing partial publication.
The target follows [Foreman contract 2 and snapshot format 1 at release 0.61.0](https://github.com/vulcancodehq/foreman/blob/v0.61.0/contract/CONTRACT.md), the publisher's minimum.
Foreman's current CLI and full-repository `lint` remain authoritative. These
rules specify publication identity, not a second implementation of Foreman lint.

## Identity and comparison

Version-2 manifests use receipt_version 1, content digests and publish-backlog:v1 markers; these version the publication format, not the manifest. Never rewrite an applied manifest or receipt.

The publisher appends one hidden **final body line** per created issue:

```text
<!-- publish-backlog:v1 batch=<batch-key> item=<item-key> digest=sha256:<64-hex> -->
```

The digest is SHA-256 over RFC 8785 canonical JSON of
`{title, type, labels, milestone, body}`. Sort and deduplicate labels; exclude
only the tool-added staging `foreman: hold`. For `body`, convert CRLF to LF,
remove the marker line, and remove trailing whitespace at the end. Make no
other normalization. Before release the marker must remain the final body line.
After release, find exactly one complete marker line anywhere in the body:
Foreman may append its own section after it. `milestone` is its title, or
`null` for an Epic with none.
The final body including marker must fit GitHub's 65,536-character limit.
Native relations are outside this digest and are read back separately. A
duplicate or conflicting marker is ambiguous and stops recovery. For an item
not yet released, the receipt and marker digests must agree. A remote content
digest differing from both indicates a human edit; any other disagreement is
also ambiguous and stops rather than overwriting remote content. Released
items follow the retry rule below instead of this content comparison.

The private receipt has `receipt_version: 1`, `repository`, `batch_key`,
`manifest_digest` (SHA-256 of RFC 8785 canonical manifest JSON),
`foreman_contract`, and an `items` map keyed by item key. Each entry contains
`state`, `issue_number`, `node_id`, `content_digest`, `staging_hold_added`, and
`updated_at`. States progress `planned` → `create_requested` → `created` →
`relations_applied` → `verified` → `released`; `ambiguous` is terminal pending
human reconciliation. A pre-create entry has null remote IDs/digest until known.
Receipts are outside version control. Apply stores `receipt.json` under
`${XDG_STATE_HOME:-~/.local/state}/publish-backlog/<lowercase-owner>/<lowercase-repo>/<batch-key>/`.
`--state-dir` replaces that directory. It refuses a directory in a Git work tree.
The directory has mode 0700; the receipt and exclusive `lock` have mode 0600.
Receipt updates use a same-directory temporary file, fsync and rename. The lock
records PID, host and start time. An existing lock is never broken automatically;
the operator must confirm no publisher is running before removing it.

Before retrying an ambiguous create, search the target for the exact
repository/batch/item marker identity, then compare digest, receipt, and native
relations. Never infer identity from title or create a second issue while a
matching or conflicting marker remains unresolved. V0 assumes one publisher per
batch. A local lock and remote marker checks help recovery but provide no
cross-machine transaction guarantee. A changed manifest digest for an applied
batch is refused. The publisher does not rewrite existing active work.

## Phase boundaries

1. **Preview:** validate intent and target compatibility; read a current tracker
   snapshot; show milestones, issues, relations, coverage gaps and overlap
   candidates; run projected full-repository `foreman lint`. Read-only.
2. **Apply:** require explicit repository and reviewed manifest, recheck current
   state, then create new items with staging `foreman: hold` and receipts.
3. **Verify:** attach native parent and blocked-by relations, read them back,
   compare content to reviewed intent, then run real full-repository `foreman lint`.
   Any failure leaves affected work held.
4. **Release:** an explicit action after complete verification removes only
   tool-owned staging holds. Preserve intentional holds, human/decision/approval
   labels and date gates. On a partial retry, read back the whole batch's native
   relations. For items already recorded `released`, check marker identity,
   relations, and the expected hold state only; do not compare their content
   digest or other labels with the pre-release manifest. For items not yet
   `released`, repeat the pre-release content and gate checks before removing
   their staging holds. Record `released` only after the hold update is read
   back. If a hold removal succeeded but its receipt update did not, stop for
   reconciliation rather than guessing ownership from the label alone.

Once an item is released, GitHub and Foreman may legitimately change its body
and `spec:` label. Such changes do not block completion of a partially released
batch, provided the marker identity, native relations, and expected hold state
still match. A relation or marker conflict stops the retry without rewriting it.

Release checks hold ownership using paged GitHub issue events. A tool-added
staging hold is removable only while present, with no `unlabeled` event and at
most one `labeled` event for `foreman: hold`, made by the authenticated login.
An intentional manifest hold is never removed. Verify and release read the full
native parent, sub-issue and blocked-by connections for each batch item with
`totalCount`; a truncated connection or unexpected edge is refused. Native
relations are attached only in verify and read back before recording progress.
No phase starts Foreman or configures the target repository.
