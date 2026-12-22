---
name: shape-product
description: Shape a rough idea into a durable product specification through a challenging interview. Use to start shaping, resume from an existing specification, or change a settled product answer.
metadata:
  author: vulcancodehq
  status: draft
---

# Shape a product

Turn the founder's rough idea into a reviewable specification for the first coherent release while preserving the wider vision. This is a draft interview method; completion of the document is not customer validation or permission to launch.

## Capabilities and home

File read/write access in a planning home is required. On first use, confirm an existing product repository or a directory named by the founder; never write the product specification inside this skill. Use `specification.md` by default. The specification is the only durable interview state: do not create a separate session log. Research supplied files, code, documents, and the web when available. If a research capability is unavailable, mark each fact that needs it as an open question with **research needed**, the missing capability, and the affected requirements. Never infer the missing fact.

## Work the interview

For a new specification, adapt [the template](assets/specification-template.md). Before creating or editing any section, read [the specification contract](references/specification-contract.md). Before planning each question round, read [the interview guide](references/interview.md). Start from the founder's freeform description and supplied artifacts; reflect the understood product back and preserve unusual wording. Research discoverable facts before asking. Ask consequential choices and make recommendations; handle routine choices within the founder's recorded delegation bounds. An assessment is optional evidence, and its score is never a gate.

Write each round's questions into `Open questions` when asked. After every answered round, update the specification and add one `Change history` line for the session. Routine document edits need no separate approval. An interruption should lose at most the answers in flight.

Ask one round, end the turn, and wait.

For an existing specification or a changed answer, read [resume and change](references/resume-and-change.md) before continuing. The file on disk is authoritative, including manual edits. Do not repeat settled questions or silently replace a decision with the latest message.

## Scope and UX

Cover product behavior, experience, engineering, economics, delivery, learning, and operations adaptively. Record the intended `release-1` boundary and broad `later` scope; a current restriction or missing authority does not narrow a later feature unless the founder explicitly extends it to that feature. Do not decompose a release into journeys, issues, milestones, or a manifest here. Capture UX uncertainties under `Experience` and `Open questions`, including the flow, failure states, accessibility, and what a design would need to test. Read [UX artifacts](references/ux-artifacts.md) before proposing, creating, accepting, or walking through a wireframe or prototype, when a founder supplies a design, or when an accepted answer, acceptance with changes, or later correction alters behavior depicted in an existing `ux/` artifact.

Tell the founder the specification is ready for release planning when all eight coverage rows have a disposition and reason, every active `release-1` requirement has a verifiable outcome and at least one behavior example, and every unresolved consequential choice is a visible `Q-` row naming affected requirements. A `Q-` row asked in the current session counts toward readiness only after the founder responds to its round; “I don't know,” an explicit defer, and “proceed with it gated” count as responses. While any round is pending, Shape remains in progress. Mention release planning generically; this skill does not depend on another package. Shaping does not authorize publishing, launching, spending, deploying, or contacting anyone.
