# Product specification contract (draft v1)

Use Markdown in the product's planning home. The specification records product
intent and its changes; GitHub owns issue state. Use stable `REQ-001`, `D-001`,
and `Q-001` style identifiers. IDs are never renumbered or reused.

## Required sections

| Section                  | Required content                                                                                                                                                                                                       |
| ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Vision                   | Audience, problem, intended outcome, alternatives, and the wider vision.                                                                                                                                               |
| Release scope            | The committed first coherent release (`release-1`), its exclusions, and broadly described `later` scope.                                                                                                               |
| Requirements             | Each ID, status (`active`, `superseded`, `withdrawn`), a verifiable outcome, and assignment (`release-1` or `later`). A superseded ID links its replacement; superseded and withdrawn IDs retain a reason and history. |
| Behavior examples        | Concrete success, failure, and recovery examples tied to requirement IDs.                                                                                                                                              |
| Constraints              | Product, technical, cost, privacy, accessibility, and delivery boundaries, with source or owner.                                                                                                                       |
| Coverage                 | All eight topic rows below, each with `decided`, `unresolved`, `deferred`, or `inapplicable` and a reason or reference. Blank cells mean a gap.                                                                        |
| Evidence and assumptions | Each claim tagged `fact`, `hypothesis`, or `assumption`, with source, date where relevant, and limits. Founder approval of a prototype is a decision, never customer validation.                                       |
| Decisions                | Each ID, date, decider, rationale, affected requirements, and supersession link if changed. Retain old decisions.                                                                                                      |
| Open questions           | Each ID, affected requirements, consequential yes/no, options or research needed, and intended decision owner.                                                                                                         |
| Change history           | Date, changed answer or evidence, affected requirement IDs, decisions, prototypes, and proposed issue keys.                                                                                                            |

The coverage rows are **Purpose and audience; Scope and economics; Experience;
Behavior and domain; Data and integrations; Quality and operations; Delivery and
learning; Platform-specific concerns**. The dispositions describe knowledge,
not delivery status. A `deferred` row states why it can wait; an `inapplicable`
row explains why. A consequential unresolved question remains visible and gates
dependent release work. Routine choices can be recorded with their delegated
bounds. The specification does not require an assessment score.

If a prototype is used, name the question it tests, the observed result and its
limits, and the resulting decision. Put accepted behavior in the specification,
not only in the prototype. When an answer changes, preserve its prior decision
and trace the affected requirements and proposed issues before continuing.

The Open questions table uses `| ID | Affected requirements | Consequential | Owner | Options and recommendation |`. Owner is `founder`, `investigation`, or `coordinator (within D-NNN)`. Coordinator ownership requires a founder delegation decision whose rationale lists `Delegates: <class>[, <class>]` from acceptance-change, design-approval, design-adoption, visual-qa-override, pr-closure, implementation-choice, product-choice, issue-intake, organization-issue-intake, issue-closure, issue-closure-not-planned, issue-reclassification, recovery-followup, scope-amendment, retry-extension, main-revert, production-measurement and staged-verification. It grants no runtime authority; the founder creates a Foreman grant separately. Product or preference calls belong to founder-owned questions on `needs: decision`; `needs: human` is for human actions.
