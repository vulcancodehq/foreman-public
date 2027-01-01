# RFC template

The canonical path of a checked-in RFC is `docs/rfcs/YYYY-MM-DD-<slug>.md`. Use the drafting date and a slug of lowercase ASCII letters and digits separated by single hyphens. Choose another slug if that path exists at the pinned SHA. A merged RFC is immutable: an amendment is a new dated file that names the one it amends.

Keep every section. Write "None" with a reason when a section has no content.

```markdown
# <Title>

**Status**: Research-only (unverified) (`YYYY-MM-DD`, commit `<sha>`)
**Context**: <who runs this, on what, and the constraints that shape the design>

## 1. Summary

<The problem, the proposed outcome, the delivery order and the recommended first change.>

## 2. How it works today

<Current behaviour at the pinned commit, citing `path#symbol` for each fact.>

## 3. Verified findings

<Numbered findings. Each cites its evidence at the pinned commit and says what follows from it.>

## 4. Decisions

<Decisions the founder has made, with dates. Then open decisions, each with options, a recommendation and its trade-off.>

## 5. Proposals (ordered)

### <Proposal title>

- **What changes**: <files, symbols and behaviour>
- **Blast radius & siblings**: <every caller, surface and format: changed, or excluded with a reason; one owner for each shared interface>
- **Invariants & safety gates**: <rules that must keep holding, and any production gate>
- **Expected effect**: <the observable improvement, with its measurement when there is one>
- **Done when**: <observable outcomes, not test files or steps>

### Filing table

| Item                        | Type   | `area:` | `priority:` | Milestone                                   | `blocked-by`         |
| --------------------------- | ------ | ------- | ----------- | ------------------------------------------- | -------------------- |
| Closing documentation issue | Task   | <area>  | <pN>        | <title, or omitted with the exception used> | <item names or none> |
| <Epic, or the single issue> | <type> | <area>  | <pN>        | <title, or omitted with the exception used> | <item names or none> |
| <Leaf, with its proposal>   | <type> | <area>  | <pN>        | <title, or omitted with the exception used> | <item names or none> |

## 6. Not verified / post-launch measurements

<Each unverified claim, why it is unverified and the observation that would settle it.>

## Appendix: Verification log

<Grounding checks completed and their gaps. State that no independent verification has run.>
```

The status names only checks that ran against this text. "Verified findings" means verified by the author at the pinned commit; it does not change the unverified status.

The Filing table lists every issue that an approval can authorize. Use either one Epic with at least two leaves or one single issue, and keep the closing documentation issue only when the target repository requires a PR to close one. Take each `area:` and `priority:` from the target's configuration, or write "None" for a field that its tracker lacks. When the repository requires a milestone, name an open one that fits, or write "omitted" with the exception the founder is asked to approve. List each native `blocked-by` edge by item name, without cycles. Describe a blocker that already exists in words, and give its number only in the session, because issue numbers stay out of the checked-in text.

## Public-mirror hygiene

Checked-in RFCs can be mirrored publicly, so prepare the draft as public text. Search the whole file, code blocks included, and remove:

- private repository slugs, private tracker URLs, and private issue or PR numbers;
- names of local skills that the repository does not ship;
- hostnames, account names and personal data;
- credentials, tokens and private keys, including expired or partial ones;
- absolute home, temporary and local-state paths, including those in quoted command output.

Cite repository files as backticked repo-relative paths. Use a relative link only when its target exists at the pinned SHA. Put raw logs and transcripts in the run directory and summarize what they establish.
